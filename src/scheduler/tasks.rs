use super::Task;
use crate::movies::{self, Admission, SourceKey};
use anyhow::{Context, Result, bail, ensure};
use riverqueue::{Client, Job, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

pub struct Maintenance(pub PgPool);

fn budget(name: &str) -> Duration {
    Duration::from_secs(match name {
        "musicbrainz_snapshot" => 48 * 3600,
        "musicbrainz_sync" => 3600,
        _ => 300,
    })
}

impl Worker<Task> for Maintenance {
    type Error = anyhow::Error;
    fn timeout(&self, job: &Job<Task>) -> WorkerTimeout {
        // River needs a finite timeout to rescue a crashed process.
        WorkerTimeout::After(budget(&job.args.name) + Duration::from_secs(30))
    }
    async fn work(&self, ctx: WorkContext, job: Job<Task>) -> Result<WorkOutcome> {
        let pool = &self.0;
        let name = job.args.name.as_str();
        let claimed=sqlx::query("UPDATE task_run SET started_at=now() WHERE job_id=$1 AND name=$2 AND started_at IS NULL AND finished_at IS NULL")
            .bind(job.id()).bind(name).execute(pool).await?;
        if claimed.rows_affected() == 0 {
            return Ok(WorkOutcome::Cancel);
        }
        let result = tokio::select! {
            _=ctx.cancellation_token().cancelled()=>None,
            result=tokio::time::timeout(budget(name),execute(pool,ctx.client().context("missing client")?,name))=>Some(result),
        };
        // Raw upstream errors, connection settings and secrets stay out of River and /stats.
        let (outcome, affected, delivery) = match result {
            Some(Ok(Ok(n))) => ("completed", n, WorkOutcome::Complete),
            None => ("cancelled", None, WorkOutcome::Cancel),
            _ => {
                tracing::warn!(task = name, job_id = job.id(), "scheduled task failed");
                ("failed", None, WorkOutcome::Discard)
            }
        };
        sqlx::query("UPDATE task_run SET finished_at=now(),outcome=$2,affected=$3 WHERE job_id=$1")
            .bind(job.id())
            .bind(outcome)
            .bind(affected)
            .execute(pool)
            .await?;
        Ok(delivery)
    }
}

async fn execute(pool: &PgPool, jobs: &Client, name: &str) -> Result<Option<i64>> {
    match name {
        "cleanup" => {
            movies::park_abandoned(pool).await?;
            let result=sqlx::query("DELETE FROM task_run WHERE job_id IN
               (SELECT job_id FROM task_run WHERE finished_at < now()-interval '30 days' ORDER BY job_id LIMIT 5000)")
               .execute(pool).await?;
            Ok(Some(result.rows_affected() as i64))
        }
        "anidb_titles" => {
            ensure!(
                std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_none(),
                "fixture mode"
            );
            let result = crate::catalog::anime::titles::sync(pool, None).await?;
            Ok(Some(if result.changed {
                i64::from(result.titles)
            } else {
                0
            }))
        }
        "refresh" => Ok(Some(refresh(pool, jobs).await?)),
        "musicbrainz_sync" | "musicbrainz_snapshot" => {
            // Reuse the standalone, logging-isolated importer. A scheduled
            // reconciliation must never bootstrap a multi-GB database.
            ensure!(
                sqlx::query_scalar::<_, bool>(
                    "SELECT to_regclass('mb_index.checkpoint') IS NOT NULL"
                )
                .fetch_one(pool)
                .await?,
                "initialize the mirror first"
            );
            let snapshot = name == "musicbrainz_snapshot";
            let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
            cmd.kill_on_drop(true).arg("musicbrainz").arg(if snapshot {
                "snapshot"
            } else {
                "sync"
            });
            let source = if snapshot {
                "HEYA_METADATA_SNAPSHOT_DIR"
            } else {
                "HEYA_METADATA_FEED_DIR"
            };
            if let Some(dir) = std::env::var_os(source) {
                cmd.arg("--directory").arg(dir);
            }
            ensure!(cmd.status().await?.success(), "import failed");
            Ok(None)
        }
        "clickhouse_flush" => Ok(Some(crate::archive::flush(pool).await?)),
        _ => bail!("unknown task"),
    }
}

// One bounded pass over successful, directly identified observations. Respect
// provider cooldowns, existing admission budgets and the last good publication.
async fn refresh(pool: &PgPool, jobs: &Client) -> Result<i64> {
    let providers: Vec<String> = std::env::var("HEYA_METADATA_REFRESH_PROVIDERS")
        .context("set refresh providers")?
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    ensure!(!providers.is_empty(), "set refresh providers");
    let rows: Vec<SourceKey>=sqlx::query_as(
        "SELECT s.provider,s.kind,s.external,s.language FROM source_record s
         JOIN entity e ON e.id=s.entity_id AND NOT e.retired AND e.kind=s.kind
         JOIN provider_gate g ON g.provider=s.provider AND NOT g.paused AND g.next_start<=now()
         WHERE s.provider=ANY($1) AND s.state='ready' AND s.fresh_until<=now()
           AND s.kind IN ('movie','tv','anime','artist','release_group','release','person')
           AND EXISTS(SELECT FROM claim c WHERE c.entity_id=e.id AND c.scheme=s.provider AND c.value=s.external)
           AND (s.checked_at < now()-interval '30 days' OR
                (s.kind IN ('artist','tv','anime') AND s.checked_at < now()-interval '7 days') OR
                (coalesce(s.facts,s.document)->>'date' >= to_char(current_date-90,'YYYY-MM-DD')))
         ORDER BY s.fresh_until,s.generation LIMIT 5")
        .bind(&providers).fetch_all(pool).await?;
    let mut admitted = 0;
    for key in rows {
        if matches!(
            movies::admit(pool, jobs, Uuid::nil(), &key, None, false, None).await?,
            Admission::Pending(_)
        ) {
            admitted += 1;
        }
    }
    Ok(admitted)
}
