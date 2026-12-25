//! Durable UTC schedules. Only the producer needs to run cron. It never
//! starts a River consumer or owns provider credentials.
mod tasks;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use riverqueue::{
    Client, CronSchedule, InsertOpts, JobArgs, PeriodicSchedule, database::begin_postgres,
    jiff::Timestamp,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use tasks::Maintenance;
#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "maintenance")]
pub(crate) struct Task {
    name: String,
    /// Its row in `task_runs`.
    run: i64,
}

/// The tasks there are, with their first schedule and whether it runs at once.
const TASKS: [(&str, &str, bool); 9] = [
    ("cleanup", "17 * * * *", true),
    ("refresh", "*/15 * * * *", false),
    ("anidb_titles", "10 17 * * *", false),
    ("thexem_maps", "20 5 * * *", true),
    // Hourly, for titles that have been read since. The packs once a day.
    ("viewing_orders", "40 * * * *", true),
    // After the orders, which go before these.
    ("anime_collections", "50 * * * *", true),
    ("musicbrainz_sync", "25 * * * *", false),
    ("musicbrainz_snapshot", "40 2 * * 0", false),
    // Does nothing without its list of pairs.
    ("artist_join", "*/2 * * * *", true),
];

/// A paused task is due never.
const PAUSED: &str = "infinity";

/// Add the tasks that a new database does not have yet.
async fn seed(pool: &PgPool) -> sqlx::Result<()> {
    for (name, schedule, enabled) in TASKS {
        sqlx::query(
            "INSERT INTO tasks(name,schedule,next_run_at)
             VALUES($1,$2,CASE WHEN $3 THEN now() ELSE $4::timestamptz END) ON CONFLICT DO NOTHING",
        )
        .bind(name)
        .bind(schedule)
        .bind(enabled)
        .bind(PAUSED)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum Command {
    /// Dispatch due schedules once, then exit.
    Once,
    /// Print schedules, their next run and latest result.
    List,
    /// Show the last 50 dispatches.
    History,
    /// Set a five-field UTC cron expression and enable this task.
    Set { name: String, expression: String },
    /// Stop future dispatches. Already queued work can finish.
    Pause { name: String },
    /// Enable future dispatches at the next UTC slot.
    Resume { name: String },
    /// Enqueue once even when paused, preserving the normal schedule.
    Run { name: String },
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, schemars::JsonSchema)]
pub struct Schedule {
    pub name: String,
    pub expression: String,
    pub next_run: Option<String>,
    pub last_run: Option<String>,
    pub state: Option<String>,
    pub affected: Option<i64>,
}

pub async fn schedules(pool: &PgPool) -> sqlx::Result<Vec<Schedule>> {
    sqlx::query_as(
        "SELECT t.name,t.schedule AS expression,
            CASE WHEN isfinite(t.next_run_at)
              THEN to_char(t.next_run_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') END AS next_run,
            to_char(r.started_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') AS last_run,
            coalesce(r.outcome,CASE WHEN r.id IS NOT NULL THEN 'running' END) AS state,
            r.affected::bigint AS affected
         FROM tasks t LEFT JOIN LATERAL
           (SELECT * FROM task_runs WHERE name=t.name ORDER BY id DESC LIMIT 1) r ON true
         ORDER BY t.name",
    )
    .fetch_all(pool)
    .await
}

fn next(expression: &str, now: i64) -> Result<i64> {
    ensure!(
        expression.len() <= 128 && expression.split_whitespace().count() == 5,
        "expected five UTC cron fields"
    );
    let cron = CronSchedule::parse(expression)?;
    Ok(cron
        .next(Timestamp::from_second(now)?)
        .context("no future occurrence")?
        .as_second())
}

pub async fn command(pool: &PgPool, command: Command) -> Result<()> {
    seed(pool).await?;
    match command {
        Command::List => crate::cli::json(&schedules(pool).await?),
        Command::History => {
            let rows: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT to_jsonb(r) FROM task_runs r ORDER BY id DESC LIMIT 50")
                    .fetch_all(pool)
                    .await?;
            crate::cli::json(&rows)
        }
        Command::Once | Command::Run { .. } => {
            let manual = if let Command::Run { name } = command {
                Some(name)
            } else {
                None
            };
            let count = tick(
                pool,
                &Client::builder(pool.clone()).build()?,
                manual.as_deref(),
            )
            .await?;
            ensure!(
                manual.is_none() || count == 1,
                "unknown task or already queued"
            );
            println!("Queued {count} task(s)");
            Ok(())
        }
        other => {
            let (name, expr, enabled) = match other {
                Command::Set { name, expression } => (name, Some(expression), true),
                Command::Pause { name } => (name, None, false),
                Command::Resume { name } => (name, None, true),
                _ => unreachable!(),
            };
            let mut tx = pool.begin().await?;
            let (spec, now): (String, i64) = sqlx::query_as(
                "SELECT schedule,floor(extract(epoch FROM now()))::bigint FROM tasks
                 WHERE name=$1 FOR UPDATE",
            )
            .bind(&name)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown task")?;
            let spec = expr.unwrap_or(spec);
            let due = if enabled {
                Some(next(&spec, now)? as f64)
            } else {
                None
            };
            sqlx::query(
                "UPDATE tasks SET schedule=$2,
                    next_run_at=coalesce(to_timestamp($3),'infinity') WHERE name=$1",
            )
            .bind(name)
            .bind(spec)
            .bind(due)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

pub async fn run(pool: PgPool, stop: CancellationToken) -> Result<()> {
    seed(&pool).await?;
    // Our viewing order files are part of the build, so a new one has not run.
    if let Err(error) = crate::catalog::viewing_orders::wake(&pool).await {
        tracing::warn!("could not check the viewing order files: {error:#}");
    }
    let jobs = Client::builder(pool.clone()).build()?;
    let mut timer = tokio::time::interval(Duration::from_secs(10));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tracing::info!("scheduler started");
    loop {
        tokio::select! {
            _=stop.cancelled()=>return Ok(()),
            _=timer.tick()=>if let Err(error)=tick(&pool,&jobs,None).await{
                tracing::error!(%error,"could not enqueue scheduled tasks");
            }
        }
    }
}

async fn tick(pool: &PgPool, jobs: &Client, manual: Option<&str>) -> Result<usize> {
    let mut tx = begin_postgres(pool).await?;
    let due: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT name,schedule,floor(extract(epoch FROM now()))::bigint
        FROM tasks WHERE CASE WHEN $1::text IS NULL THEN next_run_at<=now() ELSE name=$1 END
        ORDER BY name FOR UPDATE SKIP LOCKED",
    )
    .bind(manual)
    .fetch_all(&mut *tx)
    .await?;
    let mut count = 0;
    for (name, spec, now) in due {
        // Reap a run that a stopped process left. No task takes longer.
        sqlx::query(
            "UPDATE task_runs SET outcome='interrupted',finished_at=now()
             WHERE name=$1 AND finished_at IS NULL AND started_at<now()-CASE name
                WHEN 'musicbrainz_snapshot' THEN interval '49 hours' ELSE interval '2 hours' END",
        )
        .bind(&name)
        .execute(&mut *tx)
        .await?;
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM task_runs WHERE name=$1 AND finished_at IS NULL)",
        )
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
        if !busy {
            let run: i64 =
                sqlx::query_scalar("INSERT INTO task_runs(name) VALUES($1) RETURNING id::bigint")
                    .bind(&name)
                    .fetch_one(&mut *tx)
                    .await?;
            // A full import runs for days. The other tasks do not wait for it.
            let queue = if name == "musicbrainz_snapshot" {
                "imports"
            } else {
                "maintenance"
            };
            jobs.insert(Task {
                name: name.clone(),
                run,
            })
            .opts(InsertOpts::default().with_queue(queue).with_max_attempts(1))
            .tx(&mut tx)
            .await?;
            count += 1;
        }
        // Coalesce missed slots across downtime. A manual run never shifts the schedule.
        if manual.is_none() {
            sqlx::query("UPDATE tasks SET next_run_at=to_timestamp($2) WHERE name=$1")
                .bind(&name)
                .bind(next(&spec, now)? as f64)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(count)
}
