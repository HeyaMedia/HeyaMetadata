//! One job of a source: ask, judge the answer, save it or refuse it, and close
//! the source when its answers are no longer what they were.

use anyhow::Result;
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use uuid::Uuid;

use super::{Read, Reader, Record, Target, contract, public, store};
use crate::{
    movies::{self, Provider},
    sources::{self, Finish},
};

/// A row of `sources` that this worker has claimed.
pub(crate) struct Job {
    pub source: i32,
    pub attempts: i16,
    pub provider: String,
    pub section: String,
    /// The public ID of the item.
    pub key: String,
}

/// What came back, before anyone looked at what it says.
pub(crate) struct Answer {
    pub status: u16,
    /// Seconds, from `Retry-After`.
    pub wait: Option<u64>,
    pub body: Vec<u8>,
}

/// How one request ended.
pub(super) enum Verdict {
    Record(Box<Record>),
    Missing,
    Next(String),
    Broken(String),
    RobotCheck,
    Limited(u64),
    KeyRejected,
    Refused(u16),
    /// No answer, or a fault of the server that passes.
    Transient,
}

const HOUR: u64 = 3600;
/// Tries for one demand.
const ATTEMPTS: i16 = 3;
/// Requests for one record.
const STEPS: usize = 3;
/// Of the last [`RECENT`] answers so many may break the contract. One more, and
/// it is the source that changed, not a record.
const BROKEN: i64 = 5;
const RECENT: i64 = 20;
/// So many earlier answers say how full a record usually is.
const KNOWN: i64 = 50;
/// Good tries in a row that open a source again.
const GOOD: i16 = 3;

pub(super) fn judge(
    reader: &dyn Reader,
    target: &Target,
    step: Option<&str>,
    answer: Option<&Answer>,
) -> Verdict {
    let Some(answer) = answer else {
        return Verdict::Transient;
    };
    if contract::robot_check(&answer.body) {
        return Verdict::RobotCheck;
    }
    match answer.status {
        200 => match reader.read(target, step, &answer.body) {
            Read::Record(record) => Verdict::Record(record),
            Read::Missing => Verdict::Missing,
            Read::Next(step) => Verdict::Next(step),
            Read::Broken(why) => Verdict::Broken(why),
        },
        404 if reader.not_found_is_missing() => Verdict::Missing,
        429 => Verdict::Limited(answer.wait.unwrap_or(60)),
        503 if answer.wait.is_some() => Verdict::Limited(answer.wait.unwrap_or(60)),
        401 | 403 if reader.keyed() => Verdict::KeyRejected,
        status @ (401 | 403) => Verdict::Refused(status),
        408 | 500..=599 => Verdict::Transient,
        status => Verdict::Broken(format!("HTTP status {status}")),
    }
}

pub(crate) async fn work(pool: &PgPool, provider: &Provider, job: &Job) -> Result<()> {
    let Some(reader) = super::for_job(&job.provider, &job.section) else {
        return end(pool, job, Finish::Failed("provider_disabled")).await;
    };
    let target = match Uuid::parse_str(&job.key) {
        Ok(id) => store::target(pool, id).await?,
        Err(_) => None,
    };
    // The item was joined with another, or there is nothing to find it by.
    let (Some(target), Some(secret)) = (target, reader.secret()) else {
        return end(pool, job, Finish::Missing).await;
    };
    let mut step: Option<String> = None;
    let (mut verdict, mut body) = (Verdict::Missing, Vec::new());
    for n in 0..STEPS {
        let Some(request) = reader.ask(&target, step.as_deref(), &secret) else {
            return end(pool, job, Finish::Missing).await;
        };
        // A second step is another request, spaced like the first.
        if n > 0 && !movies::turn(pool, reader.provider(), Duration::from_secs(30)).await? {
            return end(pool, job, Finish::Retry("rate_limited", 60)).await;
        }
        let answer = provider.fetch(&request).await;
        verdict = judge(reader, &target, step.as_deref(), answer.as_ref());
        body = answer.map(|a| a.body).unwrap_or_default();
        match verdict {
            Verdict::Next(next) => {
                step = Some(next);
                verdict = Verdict::Broken("it names one more record each time".into());
            }
            _ => break,
        }
    }
    settle(pool, reader, job, &target, verdict, &body).await
}

async fn end(pool: &PgPool, job: &Job, outcome: Finish<'_>) -> Result<()> {
    let mut tx = pool.begin().await?;
    if owned(&mut tx, job).await? {
        sources::finish(&mut tx, job.source, outcome).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// A lease that ran out means that another worker has the job now.
async fn owned(tx: &mut Transaction<'_, Postgres>, job: &Job) -> Result<bool> {
    let row: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM sources WHERE id=$1 AND state='running' AND attempts=$2 FOR UPDATE",
    )
    .bind(job.source)
    .bind(job.attempts)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

async fn settle(
    pool: &PgPool,
    reader: &dyn Reader,
    job: &Job,
    target: &Target,
    verdict: Verdict,
    body: &[u8],
) -> Result<()> {
    let provider = reader.provider();
    let mut tx = pool.begin().await?;
    // The item before its source, as everyone who saves an answer and then queues
    // the other sources of the item. Two that settle at once take turns here.
    sqlx::query("SELECT FROM items WHERE id=$1 FOR NO KEY UPDATE")
        .bind(target.item)
        .execute(&mut *tx)
        .await?;
    // What the answer says of the source holds even when the job is lost.
    let owned = owned(&mut tx, job).await?;
    health(&mut tx, reader, &job.section, &job.key, &verdict, body).await?;
    if !owned {
        tx.commit().await?;
        return Ok(());
    }
    let retry = |code, seconds| {
        if job.attempts < ATTEMPTS {
            Finish::Retry(code, seconds)
        } else {
            Finish::Failed(code)
        }
    };
    let finish = match &verdict {
        Verdict::Record(record) => {
            let changed = sources::answer(&mut tx, job.source, &reader.kept(body)).await?;
            if changed || !store::seen(&mut tx, job.source).await? {
                store::record(&mut tx, job.source, target.item, reader, record).await?;
            }
            Finish::Ready
        }
        Verdict::Missing => {
            // An LRCLIB search returns at most 20 entries. A missing result
            // does not invalidate a previously verified provider ID.
            if provider != "lrclib" {
                store::forget(&mut tx, job.source).await?;
                if !matches!(provider, "imvdb" | "youtube") {
                    public::take(&mut tx, provider, &[target.item]).await?;
                }
            }
            Finish::Missing
        }
        // What it said before stays.
        Verdict::Broken(_) | Verdict::Next(_) => Finish::Failed("invalid_response"),
        Verdict::RobotCheck => Finish::Refused("robot_check"),
        Verdict::Refused(_) => Finish::Refused("request_refused"),
        Verdict::KeyRejected => Finish::Failed("credentials_rejected"),
        Verdict::Limited(seconds) => retry("rate_limited", *seconds),
        Verdict::Transient => retry(
            "upstream_unavailable",
            if job.attempts == 1 { 15 } else { 120 },
        ),
    };
    if let Finish::Failed(code) | Finish::Retry(code, _) | Finish::Refused(code) = finish {
        let reason = match &verdict {
            Verdict::Broken(why) => Some(why.as_str()),
            _ => None,
        };
        tracing::warn!(provider, section = %job.section, source = job.source,
            attempt = job.attempts, code, reason, "source fetch failed");
    }
    let done = matches!(finish, Finish::Ready | Finish::Missing | Finish::Failed(_));
    sources::finish(&mut tx, job.source, finish).await?;
    if done && !matches!(provider, "imvdb" | "youtube") {
        // Another source can be next, now that this one has answered.
        super::plan(&mut tx, target.item).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Note how a request ended, and close or open the source by it. The daily check
/// counts too.
pub(super) async fn health(
    tx: &mut Transaction<'_, Postgres>,
    reader: &dyn Reader,
    section: &str,
    key: &str,
    verdict: &Verdict,
    body: &[u8],
) -> Result<()> {
    let provider = reader.provider();
    let (outcome, expected, filled) = match verdict {
        Verdict::Record(record) => ("good", record.expected, record.filled),
        Verdict::Missing => ("missing", 0, 0),
        Verdict::Broken(_) | Verdict::Next(_) => ("broken", 0, 0),
        Verdict::RobotCheck => ("robot_check", 0, 0),
        Verdict::Limited(seconds) => {
            return rest(tx, provider, *seconds, "rate_limited").await;
        }
        Verdict::Refused(status) => {
            tracing::warn!(provider, status, "the source refuses requests, waiting");
            return rest(tx, provider, 6 * HOUR, "requests_refused").await;
        }
        Verdict::KeyRejected => {
            sqlx::query(
                "UPDATE providers SET paused=true,reason='key_rejected',reason_since=now()
                 WHERE provider=$1 AND NOT paused",
            )
            .bind(provider)
            .execute(&mut **tx)
            .await?;
            tracing::warn!(
                provider,
                "provider rejects our key: paused until an operator resumes it"
            );
            return Ok(());
        }
        Verdict::Transient => return Ok(()),
    };
    let (closed, good): (bool, i16) = sqlx::query_as(
        "SELECT closed_at IS NOT NULL,good_tries FROM source_rules WHERE provider=$1 FOR UPDATE",
    )
    .bind(provider)
    .fetch_one(&mut **tx)
    .await?;
    let thin = outcome == "good" && thin(tx, provider, section, expected, filled, closed).await?;
    sqlx::query(
        "INSERT INTO source_reads(provider,section,outcome,expected,filled) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(provider)
    .bind(section)
    .bind(outcome)
    .bind(expected)
    .bind(filled)
    .execute(&mut **tx)
    .await?;
    if matches!(outcome, "broken" | "robot_check") {
        let reason = match verdict {
            Verdict::Broken(why) => why.as_str(),
            _ => outcome,
        };
        refuse(tx, reader, section, key, reason, body).await?;
    }

    if closed {
        let good_try = outcome == "good" && !thin;
        if good_try && good + 1 >= GOOD {
            return open(tx, provider).await;
        }
        let (tries, wait) = match outcome {
            "good" if good_try => (good + 1, 600),
            // Says nothing about the form of a record.
            "missing" => (good, 600),
            "robot_check" => (0, 24 * HOUR),
            _ => (0, 6 * HOUR),
        };
        sqlx::query("UPDATE source_rules SET good_tries=$2 WHERE provider=$1")
            .bind(provider)
            .bind(tries)
            .execute(&mut **tx)
            .await?;
        // It keeps the reason and the time that it closed.
        return wait_on(tx, provider, wait).await;
    }
    let (why, seconds) = match outcome {
        "robot_check" => ("robot_check", 24 * HOUR),
        "broken" if broken(tx, provider).await? => ("answers_changed", 6 * HOUR),
        "good" if thin => ("fields_empty", 6 * HOUR),
        _ => return Ok(()),
    };
    sqlx::query(
        "UPDATE source_rules SET closed_at=now(),closed_for=$2,good_tries=0 WHERE provider=$1",
    )
    .bind(provider)
    .bind(why)
    .execute(&mut **tx)
    .await?;
    tracing::error!(
        provider,
        why,
        "this source closed itself; nothing new is saved until three tries in a row are good"
    );
    rest(tx, provider, seconds, why).await
}

async fn broken(tx: &mut Transaction<'_, Postgres>, provider: &str) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT outcome FROM source_reads WHERE provider=$1
            ORDER BY id DESC LIMIT $2) r WHERE outcome='broken'",
    )
    .bind(provider)
    .bind(RECENT)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count >= BROKEN)
}

/// Whether records have become far emptier than they were. A closed source is
/// judged by its last answer alone.
async fn thin(
    tx: &mut Transaction<'_, Postgres>,
    provider: &str,
    section: &str,
    expected: i16,
    filled: i16,
    closed: bool,
) -> Result<bool> {
    if expected == 0 {
        return Ok(false);
    }
    // The newest rows are the ones that are judged; those behind them say how
    // full a record usually is.
    let (now, now_of, before, before_of, known): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT coalesce(sum(filled) FILTER (WHERE n<$3),0)::bigint,
            coalesce(sum(expected) FILTER (WHERE n<$3),0)::bigint,
            coalesce(sum(filled) FILTER (WHERE n>=$3),0)::bigint,
            coalesce(sum(expected) FILTER (WHERE n>=$3),0)::bigint,
            count(*) FILTER (WHERE n>=$3)
         FROM (SELECT filled,expected,row_number() OVER (ORDER BY id DESC) AS n
           FROM source_reads WHERE provider=$1 AND section=$2 AND outcome='good'
           ORDER BY id DESC LIMIT 300) r",
    )
    .bind(provider)
    .bind(section)
    .bind(RECENT)
    .fetch_one(&mut **tx)
    .await?;
    if known < KNOWN || before_of == 0 {
        return Ok(false);
    }
    let (share, of) = if closed {
        (i64::from(filled), i64::from(expected))
    } else {
        (now + i64::from(filled), now_of + i64::from(expected))
    };
    Ok(emptier((share, of), (before, before_of)))
}

/// Less than half as full.
fn emptier(now: (i64, i64), before: (i64, i64)) -> bool {
    2 * now.0 * before.1 < before.0 * now.1
}

/// Keep the last refused answers, for whoever mends the reader.
async fn refuse(
    tx: &mut Transaction<'_, Postgres>,
    reader: &dyn Reader,
    section: &str,
    key: &str,
    reason: &str,
    body: &[u8],
) -> Result<()> {
    sqlx::query(
        "INSERT INTO refused_answers(provider,section,key,reason,body) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(reader.provider())
    .bind(section)
    .bind(key)
    .bind(reason)
    .bind(sources::pack(&reader.kept(body))?)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM refused_answers WHERE provider=$1 AND id NOT IN (
           SELECT id FROM refused_answers WHERE provider=$1 ORDER BY id DESC LIMIT 20)",
    )
    .bind(reader.provider())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Ask it again as usual. The refusals from before no longer count.
pub(super) async fn open(tx: &mut Transaction<'_, Postgres>, provider: &str) -> Result<()> {
    sqlx::query(
        "UPDATE source_rules SET closed_at=NULL,closed_for=NULL,good_tries=0 WHERE provider=$1",
    )
    .bind(provider)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM source_reads WHERE provider=$1 AND outcome IN ('broken','robot_check')",
    )
    .bind(provider)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE providers SET next_start_at=now()+interval_ms*interval '1 millisecond',
           reason=NULL,reason_since=NULL WHERE provider=$1 AND NOT paused",
    )
    .bind(provider)
    .execute(&mut **tx)
    .await?;
    tracing::info!(provider, "this source is open again");
    Ok(())
}

async fn wait_on(tx: &mut Transaction<'_, Postgres>, provider: &str, seconds: u64) -> Result<()> {
    sqlx::query(
        "UPDATE providers SET next_start_at=greatest(next_start_at,now()+make_interval(secs=>$2))
         WHERE provider=$1",
    )
    .bind(provider)
    .bind(seconds as f64)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn rest(
    tx: &mut Transaction<'_, Postgres>,
    provider: &str,
    seconds: u64,
    reason: &str,
) -> Result<()> {
    wait_on(tx, provider, seconds).await?;
    sqlx::query("UPDATE providers SET reason=$2,reason_since=now() WHERE provider=$1")
        .bind(provider)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, body: &str) -> Answer {
        Answer {
            status,
            wait: None,
            body: body.into(),
        }
    }

    #[test]
    fn a_robot_check_closes_whatever_its_status_is() {
        let reader = super::super::reader("audiodb").unwrap();
        let target = Target {
            section: "artist".into(),
            ..Default::default()
        };
        let judged = |answer: Answer| judge(reader, &target, None, Some(&answer));
        let page = "<html><title>Client Challenge</title></html>";
        for status in [200, 403, 503] {
            assert!(matches!(judged(answer(status, page)), Verdict::RobotCheck));
        }
        assert!(matches!(judged(answer(403, "")), Verdict::KeyRejected));
        assert!(matches!(judged(answer(429, "")), Verdict::Limited(60)));
        assert!(matches!(judged(answer(502, "")), Verdict::Transient));
        assert!(matches!(judged(answer(302, "")), Verdict::Broken(_)));
        // Its 404 is about the key, not about a record.
        assert!(matches!(judged(answer(404, "{}")), Verdict::Broken(_)));
        assert!(matches!(
            judge(reader, &target, None, None),
            Verdict::Transient
        ));
    }

    #[test]
    fn records_are_emptier_below_half_of_what_was_usual() {
        assert!(!emptier((80, 100), (85, 100)));
        assert!(!emptier((43, 100), (85, 100)));
        assert!(emptier((42, 100), (85, 100)));
        assert!(!emptier((0, 100), (0, 100)));
    }
}
