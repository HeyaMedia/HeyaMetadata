use std::time::Duration;

use anyhow::Result;
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, QueueConfig, WorkContext, WorkOutcome, Workers,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "probe")]
struct Probe {}

pub async fn ping(pool: PgPool) -> Result<i64> {
    let client = Client::builder(pool).build()?;
    let result = client
        .insert(Probe {})
        .opts(InsertOpts::default().with_max_attempts(1))
        .await?;
    Ok(result.id())
}

async fn probe(_: WorkContext, job: Job<Probe>) -> Result<WorkOutcome> {
    tracing::info!(job_id = job.id(), "queue probe completed");
    Ok(WorkOutcome::Complete)
}

async fn dispatch_extras(pool: &PgPool, client: &Client) -> Result<()> {
    let due: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM lookup_extra WHERE due<=now() AND deadline>now())",
    )
    .fetch_one(pool)
    .await?;
    if due {
        crate::catalog::flows::dispatch(pool, client).await?;
    }
    Ok(())
}

pub async fn work(pool: PgPool, stop: tokio_util::sync::CancellationToken) -> Result<()> {
    let mut workers = Workers::new();
    workers.add_fn(probe)?;
    workers.add(crate::scheduler::Maintenance(pool.clone()))?;
    let provider = crate::movies::Provider::from_env()?;
    provider.register(&pool).await?;
    let db = pool.clone();
    workers.add_fn(move |ctx, job| crate::movies::fetch(provider.clone(), db.clone(), ctx, job))?;
    let client = Client::builder(pool.clone())
        .workers(workers)
        // Match the ceiling on running sources, fetching and publishing.
        .queue("default", QueueConfig::new(crate::movies::WORKERS as usize))
        .queue("maintenance", QueueConfig::new(1))
        .job_timeout(Duration::from_secs(30))
        .soft_stop_timeout(Duration::from_secs(15))
        .build()?;
    let mut run = client.start()?;
    let stopper = run.stopper();
    tracing::info!("worker started");
    tokio::spawn(async move {
        stop.cancelled().await;
        stopper.stop();
    });
    let mut cleanup = tokio::time::interval(Duration::from_secs(30));
    // Dispatch beside the loop below. Its other passes take seconds, and a
    // free provider slot must not wait for them.
    let dispatch = tokio::spawn(dispatch_sources(pool.clone(), client.clone()));
    let watch = tokio::spawn(watch_locks(pool.clone()));
    let mut publication = tokio::time::interval(Duration::from_secs(3));
    publication.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let stopped = run.wait();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            result=&mut stopped => {result?; break;}
            _ = publication.tick() => {
                if let Err(error) = crate::archive::catalog::drain(&pool).await {
                    tracing::error!(%error, "could not publish pending catalog records");
                }
                if let Err(error) = crate::catalog::flows::advance(&pool, &client).await {
                    tracing::error!(%error, "could not continue searches");
                }
                if let Err(error) = dispatch_extras(&pool, &client).await {
                    tracing::error!(%error, "could not dispatch optional sources");
                }
            }
            _=cleanup.tick() => if let Err(error)=crate::movies::park_abandoned(&pool).await {
                tracing::error!(%error, "could not check expired leases");
            }
        }
    }
    dispatch.abort();
    watch.abort();
    Ok(())
}

// For finding who holds the service-wide locks and what our sessions wait for,
// since the database is shared with slow storage. Two catalog reads each time,
// and only with debug logging.
async fn watch_locks(pool: PgPool) {
    let mut every = tokio::time::interval(Duration::from_secs(10));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while tracing::enabled!(tracing::Level::DEBUG) {
        every.tick().await;
        if let Err(error) = lock_report(&pool).await {
            tracing::warn!(%error, "could not look for lock holders");
        }
    }
}

async fn lock_report(pool: &PgPool) -> sqlx::Result<()> {
    let started = std::time::Instant::now();
    let mut conn = pool.acquire().await?;
    let acquire_ms = started.elapsed().as_millis() as u64;
    let waits: String = sqlx::query_scalar(
        "SELECT coalesce(string_agg(concat(wait,' ',state,'=',n),', ' ORDER BY n DESC),'') FROM (
           SELECT coalesce(wait_event_type||'/'||wait_event,'running') AS wait,state,count(*) AS n
           FROM pg_stat_activity WHERE datname=current_database() AND usename=current_user
             AND pid<>pg_backend_pid() AND state<>'idle' GROUP BY 1,2) a",
    )
    .fetch_one(&mut *conn)
    .await?;
    // A bigint advisory key below 2^32 is shown with classid 0 and objsubid 1.
    let holders: String = sqlx::query_scalar(
        "WITH gate AS (
           SELECT CASE l.objid WHEN 27090341 THEN 'admission' WHEN 27090342 THEN 'claim'
                    ELSE 'identity' END AS name, l.mode, l.granted, a.pid, a.state,
                  coalesce(a.wait_event_type||'/'||a.wait_event,'running') AS wait,
                  round(extract(epoch FROM clock_timestamp()-a.query_start)*1000) AS query_ms,
                  round(extract(epoch FROM clock_timestamp()-a.xact_start)*1000) AS xact_ms,
                  regexp_replace(left(a.query,90),'\\s+',' ','g') AS query
           FROM pg_locks l JOIN pg_stat_activity a USING(pid)
           WHERE l.locktype='advisory' AND l.classid=0 AND l.objsubid=1
             AND l.objid IN (27090341,27090342,27090343)
             AND l.database=(SELECT oid FROM pg_database WHERE datname=current_database())
         )
         SELECT concat(
           'waiting: ',coalesce((SELECT string_agg(concat(name,' ',mode,'=',n),', ') FROM (
              SELECT name,mode,count(*) AS n FROM gate WHERE NOT granted GROUP BY 1,2) w),'none'),
           '; holding: ',coalesce((SELECT string_agg(concat(name,' ',mode,' ',state,' ',wait,
              ' query_ms=',query_ms,' xact_ms=',xact_ms,' [',query,']'),' | ') FROM (
              SELECT * FROM gate WHERE granted ORDER BY mode<>'ExclusiveLock',xact_ms DESC LIMIT 5) h),'none'))",
    )
    .fetch_one(&mut *conn)
    .await?;
    tracing::debug!(
        acquire_ms,
        took_ms = started.elapsed().as_millis() as u64,
        sessions = %waits,
        locks = %holders,
        "database sessions"
    );
    Ok(())
}

async fn dispatch_sources(pool: PgPool, client: Client) {
    loop {
        let delay = match crate::movies::dispatch(&pool, &client).await {
            Ok(delay) => delay,
            Err(error) => {
                tracing::error!(%error, "could not dispatch deferred sources");
                Duration::from_secs(3)
            }
        };
        tokio::time::sleep(delay).await;
    }
}
