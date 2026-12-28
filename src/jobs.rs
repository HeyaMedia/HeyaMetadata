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

pub async fn work(pool: PgPool, stop: tokio_util::sync::CancellationToken) -> Result<()> {
    let provider = crate::movies::Provider::from_env()?;
    provider.register(&pool).await?;
    let only = crate::movies::only();
    if !only.is_empty() {
        // The queue, the lists and the sweep are with the other worker.
        tracing::info!(providers = only.join(","), "worker started for these only");
        let more = tokio::spawn(crate::catalog::more::keep(
            pool.clone(),
            provider.clone(),
            stop.clone(),
        ));
        crate::movies::run(pool, provider, stop).await?;
        more.await?;
        return Ok(());
    }
    let mut workers = Workers::new();
    workers.add_fn(probe)?;
    workers.add(crate::scheduler::Maintenance(pool.clone()))?;
    let client = Client::builder(pool.clone())
        .workers(workers)
        .queue("default", QueueConfig::new(4))
        .queue("maintenance", QueueConfig::new(1))
        .queue("imports", QueueConfig::new(1))
        .job_timeout(Duration::from_secs(90))
        .soft_stop_timeout(Duration::from_secs(15))
        .build()?;
    let mut run = client.start()?;
    let stopper = run.stopper();
    tracing::info!("worker started");
    let stopping = stop.clone();
    tokio::spawn(async move {
        stopping.cancelled().await;
        stopper.stop();
    });
    // Fetching runs beside the queue: the rows of `sources` are its own.
    let listeners = tokio::spawn(provider.clone().keep_listeners(pool.clone(), stop.clone()));
    let charts = tokio::spawn(provider.clone().keep_charts(pool.clone(), stop.clone()));
    let more = tokio::spawn(crate::catalog::more::keep(
        pool.clone(),
        provider.clone(),
        stop.clone(),
    ));
    let fetch = tokio::spawn(crate::movies::run(pool.clone(), provider, stop.clone()));
    let mut sweep = tokio::time::interval(Duration::from_secs(30));
    let stopped = run.wait();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            result=&mut stopped => {result?; break;}
            _=sweep.tick() => if let Err(error)=crate::movies::park_abandoned(&pool).await {
                tracing::error!(%error, "could not check expired leases");
            }
        }
    }
    // A queue that ended by itself must not leave the fetching behind.
    stop.cancel();
    fetch.await??;
    listeners.await?;
    charts.await?;
    more.await?;
    Ok(())
}
