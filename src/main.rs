mod budget;
mod catalog;
mod cli;
mod db;
mod edge;
mod http;
mod items;
mod jobs;
mod lead;
mod limits;
#[path = "../crates/client/src/loopback.rs"]
mod loopback;
mod movies;
mod musicbrainz;
mod redact;
mod response_body;
mod scheduler;
mod sources;
mod stats;
mod storage;
mod terms;

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{Router, body::Body, extract::ConnectInfo, serve::Listener};
use clap::Parser;
use cli::{Cli, Command};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{net::TcpListener, sync::Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;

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
        Command::Mend {
            part,
            apply,
            back,
            limit,
            examples,
        } => match (part, back) {
            (Some(part), _) => {
                catalog::mend::mend(&pool, part, apply.as_deref(), limit, examples).await?
            }
            (None, Some(back)) => catalog::mend::put_back(&pool, &back).await?,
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

/// Only the test harness holds a pipe open on stdin. Even SIGKILL closes its
/// writer. Use a cancellable read so a normal shutdown never waits for stdin.
#[cfg(unix)]
async fn test_parent_gone() {
    use std::os::fd::AsFd;
    use tokio::io::AsyncReadExt;

    if std::env::var("HEYA_TEST_PARENT_PIPE").as_deref() != Ok("1") {
        return std::future::pending().await;
    }
    let input = std::io::stdin().as_fd().try_clone_to_owned();
    let Ok(mut pipe) = input.and_then(tokio::net::unix::pipe::Receiver::from_owned_fd) else {
        return;
    };
    let _ = pipe.read(&mut [0]).await;
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM listener");
        tokio::select! {
            _ = term.recv() => {},
            () = test_parent_gone() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("draining active requests and jobs");
}

/// Timeout between requests and while reading request headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle timeout between chunks of a request body.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent connections across one listener, and per address (generous for
/// shared NATs and proxies).
const MAX_CONNECTIONS: usize = 2048;
const MAX_CONNECTIONS_PER_ADDRESS: usize = 256;

fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) >> 64 << 64)),
        v4 => v4,
    }
}

struct ConnectionLimits {
    total: Semaphore,
    per_address: Mutex<HashMap<IpAddr, usize>>,
    max_per_address: usize,
}

impl ConnectionLimits {
    fn new(total: usize, max_per_address: usize) -> Arc<Self> {
        Arc::new(Self {
            total: Semaphore::new(total),
            per_address: Mutex::new(HashMap::new()),
            max_per_address,
        })
    }

    fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionPermit> {
        let _total = self.total.try_acquire().ok()?;
        let key = peer_key(ip);
        let mut map = self
            .per_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = map.entry(key).or_default();
        if *count >= self.max_per_address {
            return None;
        }
        *count += 1;
        drop(map);
        // Transfer permit ownership safely by forgetting the borrowed guard and
        // adding a permit back on drop.
        std::mem::forget(_total);
        Some(ConnectionPermit {
            limits: Arc::clone(self),
            key,
        })
    }
}

struct ConnectionPermit {
    limits: Arc<ConnectionLimits>,
    key: IpAddr,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut map = self
            .limits
            .per_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = map.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.key);
            }
        }
        drop(map);
        self.limits.total.add_permits(1);
    }
}

async fn serve_http(
    mut socket: TcpListener,
    app: Router,
    stop: CancellationToken,
    header_timeout: Duration,
    body_timeout: Duration,
) {
    let limits = ConnectionLimits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_ADDRESS);
    let active = TaskTracker::new();
    loop {
        let (stream, address) = tokio::select! {
            () = stop.cancelled() => break,
            next = Listener::accept(&mut socket) => next,
        };
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not send without a delay");
        }
        let Some(permit) = limits.admit(address.ip()) else {
            tracing::debug!("refused connection over limit");
            drop(stream);
            continue;
        };
        let (app, stop) = (app.clone(), stop.clone());
        active.spawn(async move {
            let _permit = permit;
            let service = service_fn(move |request: axum::http::Request<Incoming>| {
                let mut request =
                    request.map(|body| Body::new(TimeoutBody::new(body_timeout, body)));
                request.extensions_mut().insert(ConnectInfo(address));
                app.clone().oneshot(request)
            });
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_timeout)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            let mut conn = std::pin::pin!(conn);
            let done = tokio::select! {
                done = conn.as_mut() => done,
                () = stop.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(error) = done {
                tracing::debug!(%error, "a connection broke off");
            }
        });
    }
    drop(socket);
    active.close();
    active.wait().await;
}

async fn roles(
    pool: &sqlx::PgPool,
    http: Option<(SocketAddr, Option<SocketAddr>, bool)>,
    worker: bool,
    cron: bool,
) -> Result<()> {
    let stop = CancellationToken::new();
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
        tokio::spawn(limits::forget());
        tokio::spawn(movies::turns::serve(pool.clone()));
        tracing::info!(address=%socket.local_addr()?,version=VERSION,"serving {TITLE}");
        let done = stop.clone();
        tasks.spawn(async move {
            serve_http(socket, router, done, HEADER_TIMEOUT, BODY_TIMEOUT).await;
            Ok(())
        });
        if let Some(listen) = musicbrainz {
            let socket = TcpListener::bind(listen)
                .await
                .context("bind the listener of the MusicBrainz API")?;
            let router = musicbrainz::api::router(db::reader(musicbrainz::api::CONNECTIONS)?);
            tracing::info!(listen=%socket.local_addr()?,"answering the MusicBrainz API");
            let done = stop.clone();
            tasks.spawn(async move {
                serve_http(socket, router, done, HEADER_TIMEOUT, BODY_TIMEOUT).await;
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

#[cfg(test)]
mod server_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn connection_limits_cap_per_address_and_total() {
        let limits = ConnectionLimits::new(3, 2);
        let a: IpAddr = "198.51.100.1".parse().unwrap();
        let b: IpAddr = "198.51.100.2".parse().unwrap();
        let p1 = limits.admit(a).unwrap();
        let p2 = limits.admit(a).unwrap();
        assert!(limits.admit(a).is_none(), "per-address limit reached");
        let p3 = limits.admit(b).unwrap();
        assert!(limits.admit(b).is_none(), "global limit reached");
        drop(p1);
        assert!(limits.admit(a).is_some(), "slot freed on drop");
        drop((p2, p3));
    }

    #[tokio::test]
    async fn silent_connection_closes_after_header_timeout() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let stop = CancellationToken::new();
        let app = Router::new().route("/ping", axum::routing::get(|| async { "ok" }));
        let server = tokio::spawn(serve_http(
            socket,
            app,
            stop.clone(),
            Duration::from_millis(80),
            Duration::from_millis(80),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .expect("server must close silent client")
            .unwrap();
        assert_eq!(read, 0);
        stop.cancel();
        server.await.unwrap();
    }
}
