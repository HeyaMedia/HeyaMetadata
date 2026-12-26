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

// One bounded pass over successful, directly identified observations. Each
// provider gets up to a tenth of its pace over the 15 minutes between runs, and
// at least one. What it queues waits in line behind every request.
async fn refresh(pool: &PgPool) -> Result<i64> {
    let providers: Vec<String> = std::env::var("HEYA_METADATA_REFRESH_PROVIDERS")
        .context("set refresh providers")?
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    ensure!(!providers.is_empty(), "set refresh providers");
    // Titles that change often, and those that are new, are read again.
    let queued = sqlx::query(
        "WITH due AS (
             SELECT d.id FROM providers p CROSS JOIN LATERAL (
                 SELECT s.id FROM sources s JOIN items i ON i.id=s.item_id
                 WHERE s.provider=p.provider
                   AND (s.state='ready' OR s.state='failed' AND s.changed_at IS NOT NULL)
                   AND s.section IN ('movie','tv','anime','artist','release_group','release','person')
                   -- A shop's lists of an artist, which exist where a server
                   -- asked for them, have the ID and the list as their address.
                   AND EXISTS(SELECT FROM external_ids e WHERE e.item_id=i.id
                              AND e.provider=s.provider
                              AND e.value=CASE WHEN s.provider='deezer' AND s.section='artist'
                                  THEN split_part(s.key,'/',1) ELSE s.key END)
                   -- Albums are listed by MusicBrainz for those it knows.
                   AND NOT (s.provider='deezer' AND s.key LIKE '%/albums' AND EXISTS(
                       SELECT FROM musicbrainz_records m WHERE m.item_id=i.id))
                   -- Lists queued together do not all come due on one day.
                   AND (s.checked_at<now()-interval '1 day'*(30+CASE WHEN s.key LIKE '%/%'
                            THEN s.id%10 ELSE 0 END) OR s.checked_at<now()-interval '1 day'
                        AND s.key NOT LIKE '%/%'
                        AND (s.checked_at<now()-interval '7 days' AND s.section IN ('artist','tv','anime')
                             OR i.date>=to_char(current_date-90,'YYYY-MM-DD')))
                 ORDER BY s.checked_at,s.id LIMIT greatest(1,90000/p.interval_ms)
             ) d
             WHERE p.provider=ANY($1) AND NOT p.paused
               AND p.blocked_until IS DISTINCT FROM 'infinity'
         ), running AS (
             -- Shows in production gain episodes and dates move. They have a
             -- share of their own, so that old answers do not push them back.
             SELECT d.id FROM providers p CROSS JOIN LATERAL (
                 SELECT s.id FROM sources s
                 WHERE s.provider=p.provider
                   AND (s.state='ready' OR s.state='failed' AND s.changed_at IS NOT NULL)
                   AND (
                       -- The season that runs now and those announced after
                       -- it, more often around an air date.
                       s.section IN ('season','anime_season') AND s.provider='tmdb'
                       AND EXISTS(SELECT FROM seasons n JOIN shows w ON w.item_id=n.show_id
                           WHERE n.item_id=s.item_id AND w.in_production AND n.number>0
                             AND n.number>=coalesce(
                                 (SELECT max(c.number) FROM seasons c JOIN items ci ON ci.id=c.item_id
                                  WHERE c.show_id=n.show_id AND c.number>0
                                    AND ci.date<=to_char(current_date,'YYYY-MM-DD')),
                                 (SELECT max(c.number) FROM seasons c WHERE c.show_id=n.show_id))
                             AND s.checked_at<now()-CASE WHEN EXISTS(
                                 SELECT FROM episodes e JOIN items ei ON ei.id=e.item_id
                                 WHERE e.season_id=n.item_id
                                   AND ei.date BETWEEN to_char(current_date-2,'YYYY-MM-DD')
                                                   AND to_char(current_date+1,'YYYY-MM-DD'))
                               THEN interval '6 hours' ELSE interval '24 hours' END)
                       -- The record of the show names a new season and says when
                       -- it ends; TVDB and others list the episodes there. AniDB
                       -- allows few requests a day.
                       OR (s.section IN ('tv','anime') AND s.provider IN ('tmdb','tvdb','anilist')
                           AND s.checked_at<now()-interval '24 hours'
                           OR s.section='anime' AND s.provider='anidb'
                           AND s.checked_at<now()-interval '3 days')
                       AND EXISTS(SELECT FROM shows w WHERE w.item_id=s.item_id AND w.in_production)
                       AND EXISTS(SELECT FROM external_ids e WHERE e.item_id=s.item_id
                                  AND e.provider=s.provider AND e.value=s.key)
                   )
                 ORDER BY s.checked_at,s.id LIMIT greatest(1,90000/p.interval_ms)
             ) d
             WHERE p.provider=ANY($1) AND NOT p.paused
               AND p.blocked_until IS DISTINCT FROM 'infinity'
         )
         UPDATE sources s SET state='waiting',attempts=0,error=NULL,retry_at=now(),
             changed_at=coalesce(s.changed_at,s.checked_at)
         FROM (SELECT id FROM due UNION SELECT id FROM running) w
         WHERE s.id=w.id AND s.state IN ('ready','failed')",
    )
    .bind(&providers)
    .execute(pool)
    .await?;
    Ok(i64::try_from(queued.rows_affected())?)
}
