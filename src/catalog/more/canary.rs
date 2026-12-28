//! A few well-known records of each source, read every day and compared with
//! what we expect. A difference only complains: in the log and on the status
//! page. It stops nothing and changes no record.

use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::{Canary, READERS, Reader, news, run, store, wikidata, wikipedia};
use crate::movies::{self, Provider};
use anyhow::Result;

const STEP: Duration = Duration::from_secs(600);

/// Run the daily checks and delete what is past its days, until `stop`.
pub(crate) async fn keep(pool: PgPool, provider: Provider, stop: CancellationToken) {
    let served = provider.served();
    let mut tick = tokio::time::interval(STEP);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        match store::tidy(&pool).await {
            Ok(0) => {}
            Ok(gone) => tracing::info!(gone, "deleted answers that are past their days"),
            Err(error) => tracing::warn!("could not delete answers past their days: {error:#}"),
        }
        if served.contains(&(news::NEWS, true)) {
            let read = tokio::select! {
                () = stop.cancelled() => return,
                read = news::round(&pool, &provider) => read,
            };
            if let Err(error) = read {
                tracing::warn!("could not read the music news: {error:#}");
            }
        }
        if served.contains(&(wikidata::FACTS, true)) {
            let read = tokio::select! {
                () = stop.cancelled() => return,
                read = wikidata::round(&pool, &provider) => read,
            };
            if let Err(error) = read {
                tracing::warn!("could not read the facts of Wikidata: {error:#}");
            }
        }
        if provider.fixture() {
            continue;
        }
        if served.contains(&(wikipedia::PROVIDER, true)) {
            let queued = tokio::select! {
                () = stop.cancelled() => return,
                queued = wikipedia::backfill(&pool) => queued,
            };
            if let Err(error) = queued {
                tracing::warn!("could not queue Wikipedia biographies: {error:#}");
            }
        }
        for reader in READERS {
            if !served.contains(&(reader.provider(), true)) {
                continue;
            }
            let checked = tokio::select! {
                () = stop.cancelled() => return,
                checked = daily(&pool, &provider, *reader) => checked,
            };
            if let Err(error) = checked {
                tracing::warn!(
                    provider = reader.provider(),
                    "could not run the daily check: {error:#}"
                );
            }
        }
    }
}

async fn daily(pool: &PgPool, provider: &Provider, reader: &dyn Reader) -> Result<()> {
    let recent: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM source_canaries WHERE provider=$1 AND checked_at>now()-interval '23 hours'",
    )
    .bind(reader.provider())
    .fetch_all(pool)
    .await?;
    for canary in reader.canaries() {
        if !recent.iter().any(|name| name == canary.name) {
            check(pool, provider, reader, &canary).await?;
        }
    }
    Ok(())
}

/// Read one of them now. None: the source rests.
pub(super) async fn check(
    pool: &PgPool,
    provider: &Provider,
    reader: &dyn Reader,
    canary: &Canary,
) -> Result<Option<String>> {
    let Some(secret) = reader.secret() else {
        return Ok(None);
    };
    let mut step: Option<String> = None;
    let mut difference = Some("no answer".to_owned());
    for _ in 0..3 {
        let Some(request) = reader.ask(&canary.target, step.as_deref(), &secret) else {
            break;
        };
        if !movies::turn(pool, reader.provider(), Duration::from_secs(60)).await? {
            return Ok(None);
        }
        let answer = provider.fetch(&request).await;
        let verdict = run::judge(reader, &canary.target, step.as_deref(), answer.as_ref());
        if let run::Verdict::Next(next) = verdict {
            step = Some(next);
            continue;
        }
        let body = answer.map(|a| a.body).unwrap_or_default();
        let mut tx = pool.begin().await?;
        run::health(
            &mut tx,
            reader,
            &canary.target.section,
            canary.name,
            &verdict,
            &body,
        )
        .await?;
        tx.commit().await?;
        difference = match verdict {
            run::Verdict::Record(record) => {
                let not: Vec<&str> = canary
                    .expect
                    .iter()
                    .filter(|(_, holds)| !holds(&record))
                    .map(|(what, _)| *what)
                    .collect();
                (!not.is_empty()).then(|| format!("not so: {}", not.join(", ")))
            }
            run::Verdict::Missing => Some("the record is gone".into()),
            run::Verdict::Broken(why) => Some(why),
            run::Verdict::RobotCheck => Some("a robot check".into()),
            run::Verdict::KeyRejected => Some("the key is rejected".into()),
            // Not about the record. It is read again at the next turn.
            _ => return Ok(None),
        };
        break;
    }
    sqlx::query(
        "INSERT INTO source_canaries(provider,name,difference) VALUES($1,$2,$3)
         ON CONFLICT(provider,name) DO UPDATE SET checked_at=now(),difference=excluded.difference",
    )
    .bind(reader.provider())
    .bind(canary.name)
    .bind(&difference)
    .execute(pool)
    .await?;
    if let Some(difference) = &difference {
        tracing::error!(
            provider = reader.provider(),
            record = canary.name,
            %difference,
            "a well-known record of this source is not as expected"
        );
    }
    Ok(difference)
}
