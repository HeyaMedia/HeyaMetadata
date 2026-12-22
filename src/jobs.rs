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
