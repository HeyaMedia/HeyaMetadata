use super::Task;
use crate::movies;
use anyhow::{Context, Result, bail, ensure};
use riverqueue::{Job, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use sqlx::PgPool;
use std::time::Duration;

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
        // A run that another delivery finished is not repeated.
        let claimed = sqlx::query(
            "UPDATE task_runs SET started_at=now() WHERE id=$1 AND name=$2 AND finished_at IS NULL",
        )
        .bind(job.args.run)
        .bind(name)
        .execute(pool)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(WorkOutcome::Cancel);
        }
        let result = tokio::select! {
            _=ctx.cancellation_token().cancelled()=>None,
            result=tokio::time::timeout(budget(name),execute(pool,name))=>Some(result),
        };
        // Raw upstream errors, connection settings and secrets stay out of River and /stats.
        let (outcome, affected, delivery) = match result {
            Some(Ok(Ok(n))) => ("completed", n, WorkOutcome::Complete),
            None => ("cancelled", None, WorkOutcome::Cancel),
            Some(Ok(Err(error))) => {
                tracing::warn!(task = name, job_id = job.id(), error = %crate::redact::error(&error),
                    "scheduled task failed");
                ("failed", None, WorkOutcome::Discard)
            }
            Some(Err(_)) => {
                tracing::warn!(
                    task = name,
                    job_id = job.id(),
                    error = "over its time limit",
                    "scheduled task failed"
                );
                ("failed", None, WorkOutcome::Discard)
            }
        };
        sqlx::query("UPDATE task_runs SET finished_at=now(),outcome=$2,affected=$3 WHERE id=$1")
            .bind(job.args.run)
            .bind(outcome)
            .bind(affected)
            .execute(pool)
            .await?;
        Ok(delivery)
    }
}

async fn execute(pool: &PgPool, name: &str) -> Result<Option<i64>> {
    match name {
        "cleanup" => {
            movies::park_abandoned(pool).await?;
            let result = sqlx::query(
                "DELETE FROM task_runs WHERE id IN (SELECT id FROM task_runs
                 WHERE finished_at<now()-interval '30 days' ORDER BY id LIMIT 5000)",
            )
            .execute(pool)
            .await?;
            crate::catalog::documents::cleanup().await?;
            crate::catalog::people::join(pool).await?;
            crate::db::tidy(pool).await?;
            // New tags have no genre until then, which can wait for the night.
            let hours = std::time::UNIX_EPOCH.elapsed()?.as_secs() / 3600;
            if hours % 24 == 3 {
                sqlx::query(include_str!("../catalog/word_genres.sql"))
                    .execute(pool)
                    .await?;
            }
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
        "thexem_maps" => {
            ensure!(
                std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_none(),
                "fixture mode"
            );
            Ok(Some(crate::catalog::anime::maps::sync(pool).await?))
        }
        "artist_join" => Ok(Some(crate::catalog::artist_join::join(pool).await? as i64)),
        "viewing_orders" => Ok(Some(crate::catalog::viewing_orders::sync(pool).await?)),
        "anime_collections" => Ok(Some(crate::catalog::anime::collections::sync(pool).await?)),
        "refresh" => Ok(Some(refresh(pool).await?)),
        "musicbrainz_sync" | "musicbrainz_snapshot" => {
            // Reuse the standalone, logging-isolated importer. A scheduled
            // reconciliation must never bootstrap a multi-GB database.
            let initialized: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT FROM musicbrainz_records)")
                    .fetch_one(pool)
                    .await?;
            ensure!(initialized, "initialize the mirror first");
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
        _ => bail!("unknown task"),
    }
}

/// Ask again for answers that grew old: after a week for shows in production,
/// titles of the last year and where a title can be watched, after 30 to 44 days
/// for the rest. Nothing is read more than once a week. Each provider gets up to
/// a tenth of its pace over the 15 minutes between runs, shows in production as
/// much again, and none once half its allowance is used. What this queues waits
/// in line behind every request.
async fn refresh(pool: &PgPool) -> Result<i64> {
    let providers: Vec<String> = std::env::var("HEYA_METADATA_REFRESH_PROVIDERS")
        .context("set refresh providers")?
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    ensure!(!providers.is_empty(), "set refresh providers");
    let queued = sqlx::query(sqlx::AssertSqlSafe(format!(
        "WITH share AS (
             SELECT p.provider,greatest(1,90000/p.interval_ms) AS places
             FROM providers p LEFT JOIN ({}) u ON u.provider=p.provider
             WHERE p.provider=ANY($1) AND NOT p.paused
               AND p.blocked_until IS DISTINCT FROM 'infinity'
               AND (u.used IS NULL OR u.used<u.allowance/2)
         ), old AS MATERIALIZED (
             SELECT s.id,s.provider,s.section,s.key,s.item_id,s.checked_at,i.date,
                 coalesce(w.in_production,false) AS running
             FROM share JOIN sources s ON s.provider=share.provider
             LEFT JOIN items i ON i.id=s.item_id
             LEFT JOIN seasons n ON n.item_id=s.item_id
             LEFT JOIN shows w ON w.item_id=coalesce(n.show_id,s.item_id)
             WHERE s.checked_at<now()-interval '7 days'
               AND (s.state='ready' OR s.state='failed' AND s.changed_at IS NOT NULL)
         ), due AS (
             SELECT id,provider,checked_at,running FROM old s
             WHERE CASE
                 -- Where a title can be watched changes at any time.
                 WHEN s.key LIKE '%/watch/providers' THEN true
                 -- The season that runs now and those announced after it.
                 WHEN s.section IN ('season','anime_season') THEN s.provider='tmdb' AND s.running
                     AND EXISTS(SELECT FROM seasons n WHERE n.item_id=s.item_id AND n.number>0
                         AND n.number>=coalesce(
                             (SELECT max(c.number) FROM seasons c JOIN items ci ON ci.id=c.item_id
                              WHERE c.show_id=n.show_id AND c.number>0
                                AND ci.date<=to_char(current_date,'YYYY-MM-DD')),
                             (SELECT max(c.number) FROM seasons c WHERE c.show_id=n.show_id)))
                 -- A source that keeps its records by our ID, once it is public.
                 WHEN s.item_id IS NULL THEN s.section IN ('artist','album')
                     AND s.checked_at<now()-interval '1 day'*(30+s.id%15)
                     AND EXISTS(SELECT FROM source_rules r WHERE r.provider=s.provider AND r.public)
                 ELSE (s.section IN ('movie','tv','anime','artist','release_group','release','person')
                         OR s.provider='omdb' AND s.section IN ('episode','anime_episode'))
                     -- Albums are listed by MusicBrainz for those it knows.
                     AND NOT (s.provider='deezer' AND s.key LIKE '%/albums' AND EXISTS(
                         SELECT FROM musicbrainz_records m WHERE m.item_id=s.item_id))
                     -- The item still has the ID that was asked for. These go by the ID of another.
                     AND (s.provider IN ('anidb','anilist','kitsu','omdb','fanart','lastfm','listenbrainz')
                         OR EXISTS(SELECT FROM external_ids e WHERE e.item_id=s.item_id
                             AND e.provider=s.provider AND e.value=split_part(s.key,'/',1)))
                     AND (s.running OR s.date>=to_char(current_date-365,'YYYY-MM-DD')
                         OR s.checked_at<now()-interval '1 day'*(30+s.id%15))
                 END
         ), turn AS (
             SELECT id,provider,row_number() OVER (PARTITION BY provider,running
                 ORDER BY checked_at,id) AS place FROM due
         )
         UPDATE sources s SET state='waiting',attempts=0,error=NULL,retry_at=now(),
             changed_at=coalesce(s.changed_at,s.checked_at)
         FROM turn t JOIN share USING(provider)
         WHERE t.place<=share.places AND s.id=t.id AND s.state IN ('ready','failed')",
        crate::budget::USAGE
    )))
    .bind(&providers)
    .execute(pool)
    .await?;
    Ok(i64::try_from(queued.rows_affected())?)
}
