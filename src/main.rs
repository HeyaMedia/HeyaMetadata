mod budget;
mod catalog;
mod cli;
mod clients;
mod db;
mod edge;
mod http;
mod items;
mod jobs;
mod lead;
mod limits;
mod movies;
mod musicbrainz;
mod redact;
mod response_body;
mod scheduler;
mod sources;
mod stats;
mod storage;
mod terms;

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result};
use axum::serve::{ListenerExt, TapIo};
use clap::Parser;
use cli::{Cli, Command};
use tokio::net::{TcpListener, TcpStream};

const NAME: &str = env!("CARGO_PKG_NAME");
const TITLE: &str = env!("CARGO_PKG_DESCRIPTION");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Unoptimised builds need far more stack for each nested step.
        .thread_stack_size(8 << 20)
        .build()?
        .block_on(start())
}

async fn start() -> Result<()> {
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

    db::ready(&pool)
        .await
        .context("check the database and run `migrate`")?;
    match cli.command {
        Command::Budget { source, limit } => {
            budget::set(&pool, &source, limit).await?;
            println!("{source} · allowance set to {limit}");
        }
        Command::Catalog(args) => args.run(&pool).await?,
        Command::Sources(args) => args.run(&pool).await?,
        Command::Musicbrainz(command) => command.run(&pool).await?,
        Command::Serve {
            listen,
            musicbrainz_listen,
            musicbrainz_public,
            worker,
            cron,
        } => {
            // The local dev watcher owns the scheduler unless explicitly split out.
            let dev_cron = std::env::var("HEYA_METADATA_DEV_ASSETS").as_deref() == Ok("1")
                && std::env::var_os("HEYA_METADATA_CRON").is_none();
            let http = Some((listen, musicbrainz_listen, musicbrainz_public));
            roles(&pool, http, worker, cron || dev_cron).await?;
        }
        Command::Worker { cron } => roles(&pool, None, true, cron).await?,
        Command::Cron { action: None } => roles(&pool, None, false, true).await?,
        Command::Cron {
            action: Some(action),
        } => scheduler::command(&pool, action).await?,
        Command::Reparse {
            provider,
            limit,
            item,
        } => {
            movies::reparse(&pool, provider.as_deref(), limit, &item).await?;
        }
        Command::ReleaseTypes => movies::release_types(&pool).await?,
        Command::ExplicitMarks { apply } => catalog::explicit::marks(&pool, apply).await?,
        Command::AnnounceReleaseTypes {
            before,
            list,
            limit,
            per_minute,
        } => {
            movies::announce_release_types(&pool, &before, list.as_deref(), limit, per_minute)
                .await?;
        }
        Command::QueueArtistLists {
            list,
            section,
            per_minute,
        } => movies::queue_artist_lists(&pool, &list, &section, per_minute).await?,
        Command::ShopPages { limit } => catalog::pages::fill(&pool, limit).await?,
        Command::JoinShopArtists { apply, limit, only } => {
            catalog::artist_join::join_shop_artists(&pool, apply.as_deref(), limit, only.as_deref())
                .await?
        }
        Command::MoveAlbums { list, apply, back } => match (list, back) {
            (Some(list), _) => {
                catalog::move_albums::move_albums(&pool, &list, apply.as_deref()).await?
            }
            (None, Some(back)) => catalog::move_albums::put_back(&pool, &back).await?,
            (None, None) => unreachable!("the command line asks for one of them"),
        },
        Command::PartReleases { list, apply, back } => match (list, back) {
            (Some(list), _) => catalog::part::part(&pool, &list, apply.as_deref()).await?,
            (None, Some(back)) => catalog::part::put_back(&pool, &back).await?,
            (None, None) => unreachable!("the command line asks for one of them"),
        },
        Command::ShopDates { before } => movies::shop_dates(&pool, &before).await?,
        Command::PictureVotes { limit, per_minute } => {
            movies::picture_votes(&pool, limit, per_minute).await?;
        }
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
            let update = sqlx::query(
                "UPDATE providers SET paused=$1,reason=CASE WHEN $1 THEN 'operator' END,
                   reason_since=CASE WHEN $1 THEN now() END WHERE provider=$2",
            )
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

/// Send the end of an answer at once, and not when the caller has confirmed
/// what came before it.
fn at_once(socket: TcpListener) -> TapIo<TcpListener, fn(&mut TcpStream)> {
    socket.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not send without a delay");
        }
    })
}

async fn roles(
    pool: &sqlx::PgPool,
    http: Option<(SocketAddr, Option<SocketAddr>, bool)>,
    worker: bool,
    cron: bool,
) -> Result<()> {
    let stop = tokio_util::sync::CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::<Result<()>>::new();
    if let Some((listen, musicbrainz, public)) = http {
        let socket = TcpListener::bind(listen)
            .await
            .context("bind HTTP listener")?;
        // Strangers have connections of their own, so that they take none from
        // the website, the media servers or the port in the trusted network.
        let reader = public
            .then(|| db::reader(musicbrainz::api::CONNECTIONS))
            .transpose()?;
        let router = http::router(pool.clone(), reader)?;
        tokio::spawn(http::warm(pool.clone()));
        tokio::spawn(http::follow_releases());
        tracing::info!(address=%socket.local_addr()?,version=VERSION,"serving {TITLE}");
        let done = stop.clone().cancelled_owned();
        tasks.spawn(async move {
            // The peer address tells the operator at the server from visitors.
            axum::serve(
                at_once(socket),
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(done)
            .await?;
            Ok(())
        });
        if let Some(listen) = musicbrainz {
            let socket = TcpListener::bind(listen)
                .await
                .context("bind the listener of the MusicBrainz API")?;
            let router = musicbrainz::api::router(db::reader(musicbrainz::api::CONNECTIONS)?);
            tracing::info!(listen=%socket.local_addr()?,"answering the MusicBrainz API");
            let done = stop.clone().cancelled_owned();
            tasks.spawn(async move {
                axum::serve(at_once(socket), router)
                    .with_graceful_shutdown(done)
                    .await?;
                Ok(())
            });
        }
    }
    if worker || cron {
        tasks.spawn(lead::run(pool.clone(), stop.clone(), worker, cron));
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
