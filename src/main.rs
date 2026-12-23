mod archive;
mod budget;
mod catalog;
mod cli;
mod clients;
mod db;
mod http;
mod jobs;
mod limits;
mod movies;
mod musicbrainz;
mod response_body;
mod scheduler;
mod stats;
mod storage;

use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command};

const NAME: &str = env!("CARGO_PKG_NAME");
const TITLE: &str = env!("CARGO_PKG_DESCRIPTION");
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // The MetaBrainz API requires query-string credentials. Keep HTTP trace
    // subscribers off even if the caller enables verbose application logging.
    if !matches!(cli.command, Command::Musicbrainz(_)) {
        cli.logging()?;
    }
    if let Command::Openapi = cli.command {
        return cli::json(&http::documented().1);
    }

    let pool = db::connect().await?;
    if let Command::Sql { file } = &cli.command {
        return db::run_file(&db::connect().await?, file).await;
    }
    if let Command::Migrate = cli.command {
        db::migrate(&pool).await?;
        println!("{TITLE} · database up to date");
        return Ok(());
    }

    if matches!(&cli.command, Command::Catalog(args) if args.before_migrations())
        && let Command::Catalog(args) = cli.command
    {
        return args.run(&pool).await;
    }

    db::ready(&pool)
        .await
        .context("check the database and run `migrate`")?;
    catalog::served::connect(&pool);
    archive::catalog::check_mode(&pool, &cli.command).await?;
    match cli.command {
        Command::Budget { source, limit } => {
            budget::set(&pool, &source, limit).await?;
            println!("{source} · allowance set to {limit}");
        }
        Command::Catalog(args) => args.run(&pool).await?,
        Command::Musicbrainz(command) => command.run(&pool).await?,
        Command::Serve {
            listen,
            local_catalog,
            public_catalog,
            worker,
            cron,
        } => {
            if local_catalog || public_catalog {
                tracing::warn!(
                    "--local-catalog and --public-catalog are retired; the catalogue is always served"
                );
            }
            // The local dev watcher owns the scheduler unless explicitly split out.
            let dev_cron = std::env::var("HEYA_METADATA_DEV_ASSETS").as_deref() == Ok("1")
                && std::env::var_os("HEYA_METADATA_CRON").is_none();
            roles(&pool, Some(listen), worker, cron || dev_cron).await?;
        }
        Command::Worker { cron } => roles(&pool, None, true, cron).await?,
        Command::Cron { action: None } => roles(&pool, None, false, true).await?,
        Command::Cron {
            action: Some(action),
        } => scheduler::command(&pool, action).await?,
        Command::Archive(command) => command.run(&pool).await?,
        Command::QueuePing => {
            let id = jobs::ping(pool.clone()).await?;
            println!("Queued probe {id}");
        }
        Command::Client(cli::ClientCommand::Add { name }) => clients::add(&pool, &name).await?,
        Command::Client(cli::ClientCommand::Revoke { name }) => {
            clients::revoke(&pool, &name).await?
        }
        Command::Movie {
            action,
            id,
            language,
        } => cli::movie(&pool, action, id, &language).await?,
        Command::Provider { action, source } => {
            let paused = matches!(action, cli::ProviderAction::Pause);
            let update = sqlx::query("UPDATE provider_gate SET paused=$1 WHERE provider=$2")
                .bind(paused)
                .bind(&source)
                .execute(&pool)
                .await?;
            anyhow::ensure!(update.rows_affected() == 1, "unknown provider");
            println!("{source} {}", if paused { "paused" } else { "resumed" });
        }
        Command::Stats { json } => {
            let stats = stats::read(&pool).await?;
            if json {
                cli::json(&stats)?;
            } else {
                stats.print();
            }
        }
        Command::Migrate | Command::Sql { .. } | Command::Openapi => unreachable!(),
    }
    archive::catalog::drain(&pool).await?;
    tokio::time::timeout(Duration::from_secs(5), pool.close()).await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM listener");
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("draining active requests and jobs");
}

async fn roles(
    pool: &sqlx::PgPool,
    http: Option<std::net::SocketAddr>,
    worker: bool,
    cron: bool,
) -> Result<()> {
    let stop = tokio_util::sync::CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::<Result<()>>::new();
    if let Some(listen) = http {
        let socket = tokio::net::TcpListener::bind(listen)
            .await
            .context("bind HTTP listener")?;
        let router = http::router(pool.clone())?;
        tracing::info!(address=%socket.local_addr()?,version=VERSION,"serving {TITLE}");
        let done = stop.clone().cancelled_owned();
        tasks.spawn(async move {
            // The peer address tells the operator at the server from visitors.
            axum::serve(
                socket,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(done)
            .await?;
            Ok(())
        });
    }
    if worker {
        tasks.spawn(jobs::work(pool.clone(), stop.clone()));
        if musicbrainz::read_enabled() && archive::catalog_enabled() {
            tasks.spawn(musicbrainz::maintain_ranking(pool.clone(), stop.clone()));
        }
        if musicbrainz::clickhouse_enabled() {
            // Without ClickHouse the service still answers from PostgreSQL.
            // The next start applies what is missing.
            tasks.spawn(async {
                let applied = async { musicbrainz::init(&archive::ClickHouse::connect()?).await };
                if let Err(error) = applied.await {
                    tracing::warn!(%error, "could not apply the ClickHouse migrations");
                }
                if let Err(error) = archive::log_sizes().await {
                    tracing::warn!(%error, "could not read the ClickHouse table sizes");
                }
                std::future::pending().await
            });
        }
    }
    if cron {
        tasks.spawn(scheduler::run(pool.clone(), stop.clone()));
    }
    let first = tokio::select! {
        _=shutdown()=>None,
        result=tasks.join_next()=>result
    };
    stop.cancel();
    while let Some(joined) = tasks.join_next().await {
        joined??;
    }
    if let Some(joined) = first {
        joined??;
    }
    Ok(())
}
