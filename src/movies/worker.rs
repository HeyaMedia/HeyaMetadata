use std::time::Duration;

use anyhow::{Context, Result};
use riverqueue::{
    InsertOpts, Job, WorkContext, WorkOutcome, database::begin_postgres, jiff::Timestamp,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{FetchSource, Provider, SourceKey, provider::Outcome};

#[derive(sqlx::FromRow)]
struct Claim {
    #[sqlx(flatten)]
    key: SourceKey,
    attempts: i32,
    expired: bool,
    continuation: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Queued {
    #[sqlx(flatten)]
    row: Claim,
    running: [i64; 4],
}

/// Requests that may wait for providers at once, over all of them. Each
/// provider has its own slots and spacing below this.
const FETCHES: i64 = 8;
/// Answers that may wait to be published, in all and from one provider. An
/// answered source gives up its provider's slot, and these bound what is held.
const PUBLISHING: i64 = 8;
const PUBLISHING_EACH: i64 = 4;
pub(crate) const WORKERS: i64 = FETCHES + PUBLISHING;

enum Start {
    Stop,
    Wait(Duration),
    Claimed(SourceKey, i32, Option<String>),
}

// Inspect the mirror without holding the admission lock. A miss or timeout
// always goes through the normal provider rate limit before a network call.
async fn mirror(
    pool: &PgPool,
    args: &FetchSource,
) -> Result<Option<(SourceKey, super::provider::Reply)>> {
    if !crate::musicbrainz::read_enabled() {
        return Ok(None);
    }
    // A continuation of an entity lookup is the target of a merged ID.
    let row: Option<Claim> = sqlx::query_as(
        "SELECT provider,kind,external,language,attempts,continuation,false AS expired
         FROM source_record WHERE generation=$1 AND state='queued' AND attempts=$2
           AND provider='musicbrainz' AND deadline>now()
           AND (continuation IS NULL AND NOT deferred
             OR continuation IS NOT NULL AND kind IN ('artist','release_group','release','recording'))",
    )
    .bind(args.generation)
    .bind(args.previous_attempts)
    .fetch_optional(pool)
    .await?;
    let target = row.as_ref().and_then(|row| row.continuation.clone());
    let key = row.map(|row| row.key);
    if let Some(key) = &key
        && target.is_none()
        && key.kind.starts_with("search_")
    {
        // Our copy is complete, so its answer is the answer. A failure here
        // retries the job. It never turns into a request to MusicBrainz.
        let Some(items) = tokio::time::timeout(
            Duration::from_secs(30),
            crate::musicbrainz::results(pool, key),
        )
        .await??
        else {
            return Ok(None);
        };
        return Ok(Some((
            key.clone(),
            super::provider::Reply {
                outcome: Outcome::Results(items),
                hold: None,
                raw: None,
            },
        )));
    }
    if let Some(key) = key
        && let lookup = target.as_ref().map_or_else(
            || key.clone(),
            |id| SourceKey::new("musicbrainz", &key.kind, id, &key.language),
        )
        && let Ok(Ok(Some(facts))) = tokio::time::timeout(
            Duration::from_secs(5),
            crate::musicbrainz::facts(pool, &lookup),
        )
        .await
        && facts.links.len() <= 10000
    {
        return Ok(Some((
            key,
            super::provider::Reply {
                outcome: Outcome::Found(Box::new(super::provider::Payload { movie: None, facts })),
                hold: None,
                raw: None,
            },
        )));
    }
    Ok(None)
}

// Lookups for these providers are put off, not lost, while they cannot be
// asked. The second value is the pause between two that are asked again.
const PUT_OFF: [(&str, i32); 2] = [("anidb", 600), ("omdb", 5)];

/// The seconds to stay away, for the first ban and for each repeated one.
fn backoff(provider: &str, bans: i32) -> i64 {
    // AniDB lifts a ban after about a day. A daily limit resets sooner.
    let (first, longest) = match provider {
        "anidb" => (24 * 3600, 7 * 24 * 3600),
        _ => (6 * 3600, 24 * 3600),
    };
    (first << (bans - 1).clamp(0, 8)).min(longest)
}

/// Settle a lookup now and ask later. Saved data stays published.
async fn later(tx: &mut crate::catalog::Tx<'_>, generation: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE source_record SET lease_until=NULL,
            state=CASE WHEN revision=0 THEN 'failed' ELSE 'ready' END,
            error_code=CASE WHEN revision=0 THEN 'later' END
         WHERE generation=$1",
    )
    .bind(generation)
    .execute(&mut **tx)
    .await?;
    crate::catalog::flows::settled(tx, generation).await
}

/// Close the gate and put off everything that waits for it.
async fn ban(tx: &mut crate::catalog::Tx<'_>, provider: &str) -> Result<()> {
    let (bans, active, recent): (i32, bool, bool) = sqlx::query_as(
        "SELECT bans, coalesce(banned_until>now(),false),
            coalesce(banned_until>now()-interval '7 days',false)
         FROM provider_gate WHERE provider=$1 FOR UPDATE",
    )
    .bind(provider)
    .fetch_one(&mut **tx)
    .await?;
    if !active {
        let bans = if recent { bans + 1 } else { 1 };
        let seconds = backoff(provider, bans);
        sqlx::query(
            "UPDATE provider_gate SET bans=$2, banned_until=now()+make_interval(secs=>$3),
              next_start=greatest(next_start,now()+make_interval(secs=>$3)),
              blocked_until=greatest(blocked_until,now()+make_interval(secs=>$3))
             WHERE provider=$1",
        )
        .bind(provider)
        .bind(bans)
        .bind(seconds as f64)
        .execute(&mut **tx)
        .await?;
        tracing::warn!(provider, bans, seconds, "provider refuses further requests");
    }
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT generation FROM source_record WHERE provider=$1 AND state='queued'
         ORDER BY deadline FOR UPDATE",
    )
    .bind(provider)
    .fetch_all(&mut **tx)
    .await?;
    for generation in waiting {
        later(tx, generation).await?;
    }
    Ok(())
}

/// AniDB's answer from the last 24 hours serves this lookup too.
async fn kept(
    pool: &PgPool,
    args: &FetchSource,
) -> Result<Option<(SourceKey, super::provider::Reply)>> {
    let row: Option<Claim> = sqlx::query_as(
        "SELECT provider,kind,external,language,attempts,continuation,false AS expired
         FROM source_record WHERE generation=$1 AND state='queued' AND attempts=$2
           AND provider='anidb' AND deadline>now() AND NOT deferred",
    )
    .bind(args.generation)
    .bind(args.previous_attempts)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let Some((_, aid, _)) = crate::catalog::anime_sources::address(&row.key) else {
        return Ok(None);
    };
    let body: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT body FROM anidb_answer WHERE aid=$1::bigint AND body IS NOT NULL
         AND requested_at>now()-interval '24 hours'",
    )
    .bind(aid)
    .fetch_optional(pool)
    .await?;
    Ok(body.map(|body| {
        let reply = super::provider::answered(&body, &row.key);
        (row.key, reply)
    }))
}

/// Claim a lookup that our copy of MusicBrainz has answered, in one statement.
/// Nothing leaves for a provider, so there is no limit to keep exact: this
/// takes no lock, and two that run at once may go a little over the counts
/// below. The number of workers bounds that. None when it cannot be claimed as
/// it is, and the full path then says why.
async fn claim_answered(
    pool: &PgPool,
    args: &FetchSource,
    key: &SourceKey,
) -> Result<Option<Start>> {
    let claimed: Option<(i32, Option<String>)> = sqlx::query_as(
        "UPDATE source_record s SET state='running', attempts=s.attempts+1,
            lease_until=now()+interval '45 seconds'
         WHERE s.generation=$1 AND s.state='queued' AND NOT s.deferred AND s.attempts=$2
           AND s.attempts<3 AND s.deadline>now()
           AND (s.provider,s.kind,s.external,s.language)=($3,$4,$5,$6)
           AND EXISTS(SELECT FROM provider_gate g WHERE g.provider=s.provider AND NOT g.paused)
           AND (SELECT count(*) FILTER(WHERE NOT deferred)<$7
                    AND count(*) FILTER(WHERE provider=$3 AND deferred)<$8
                    AND count(*) FILTER(WHERE deferred)<$9
                FROM source_record WHERE state='running')
         RETURNING s.attempts,s.continuation",
    )
    .bind(args.generation)
    .bind(args.previous_attempts)
    .bind(&key.provider)
    .bind(&key.kind)
    .bind(&key.external)
    .bind(&key.language)
    .bind(FETCHES)
    .bind(PUBLISHING_EACH)
    .bind(PUBLISHING)
    .fetch_optional(pool)
    .await?;
    Ok(claimed.map(|(attempt, next)| Start::Claimed(key.clone(), attempt, next)))
}

async fn claim(pool: &PgPool, args: &FetchSource, cached: Option<&SourceKey>) -> Result<Start> {
    if let Some(key) = cached.filter(|key| key.provider == "musicbrainz")
        && let Some(start) = claim_answered(pool, args, key).await?
    {
        return Ok(start);
    }
    let mut tx = begin_postgres(pool).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(27090342)")
        .execute(&mut *tx)
        .await?;
    let Some((paused,banned,wait_ms,slots,interval)):Option<(bool,bool,i64,i32,i32)>=sqlx::query_as(
        "SELECT paused, coalesce(banned_until>clock_timestamp(),false),
         ceil(extract(epoch FROM next_start-clock_timestamp())*1000)::bigint,slots,interval_ms
         FROM provider_gate WHERE provider=(SELECT provider FROM source_record WHERE generation=$1) FOR NO KEY UPDATE",
    )
    .bind(args.generation).fetch_optional(&mut *tx).await? else {return Ok(Start::Stop);};
    // With the row, how many are running: (this provider's, all) that fetch,
    // then (this provider's, all) that publish.
    let queued: Option<Queued> = sqlx::query_as(
        "SELECT provider,kind,external,language,attempts,continuation,deadline<=now() AS expired,
           (SELECT ARRAY[count(*) FILTER(WHERE r.provider=s.provider AND NOT r.deferred),
                         count(*) FILTER(WHERE NOT r.deferred),
                         count(*) FILTER(WHERE r.provider=s.provider AND r.deferred),
                         count(*) FILTER(WHERE r.deferred)]
            FROM source_record r WHERE r.state='running') AS running
         FROM source_record s
         WHERE generation=$1 AND state='queued' AND NOT deferred AND attempts=$2 FOR UPDATE",
    )
    .bind(args.generation)
    .bind(args.previous_attempts)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Queued { row, running }) = queued else {
        return Ok(Start::Stop);
    };
    if row.expired || row.attempts >= 3 {
        sqlx::query("UPDATE source_record SET state='failed', error_code='budget_exhausted' WHERE generation=$1")
            .bind(args.generation).execute(&mut *tx).await?;
        crate::catalog::flows::settled(&mut tx, args.generation).await?;
        tx.commit().await?;
        return Ok(Start::Stop);
    }
    let local = cached.is_some();
    anyhow::ensure!(
        cached.is_none_or(|k| k == &row.key),
        "source changed during mirror read"
    );
    // Our copy of MusicBrainz answers its searches. Wait for the copy instead
    // of asking the site.
    if !local && crate::musicbrainz::searches(&row.key) {
        return Ok(Start::Wait(Duration::from_secs(30)));
    }
    if banned && !local {
        later(&mut tx, args.generation).await?;
        tx.commit().await?;
        return Ok(Start::Stop);
    }
    if paused || (!local && wait_ms > 0) {
        return Ok(Start::Wait(if paused {
            Duration::from_secs(30)
        } else {
            Duration::from_millis(wait_ms as u64)
        }));
    }
    // A running source that is `deferred` has its answer and is publishing it.
    let [busy, fetching, answers, publishing] = running;
    if (!local && busy >= i64::from(slots))
        || fetching >= FETCHES
        || answers >= PUBLISHING_EACH
        || publishing >= PUBLISHING
    {
        return Ok(Start::Wait(Duration::from_secs(1)));
    }
    let aid = crate::catalog::anime_sources::address(&row.key)
        .filter(|_| !local && row.key.provider == "anidb")
        .map(|(_, aid, _)| aid.to_owned());
    if let Some(aid) = &aid {
        // Asked within the day, and no answer to reuse.
        let asked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM anidb_answer
             WHERE aid=$1::bigint AND requested_at>now()-interval '24 hours')",
        )
        .bind(aid)
        .fetch_one(&mut *tx)
        .await?;
        if asked {
            later(&mut tx, args.generation).await?;
            tx.commit().await?;
            return Ok(Start::Stop);
        }
    }
    // videos.list is a separate, much larger quota. Only search.list
    // consumes a credit from our rolling search allowance.
    let details = row.key.provider == "youtube" && row.continuation.is_some();
    if !local && !details && !crate::budget::reserve(&mut tx, &row.key.provider).await? {
        // The last credit was consumed after admission. Finish this intent
        // once, without an HTTP call or another scheduled River job.
        if PUT_OFF.iter().any(|(name, _)| *name == row.key.provider) {
            later(&mut tx, args.generation).await?;
        } else {
            sqlx::query("UPDATE source_record SET state='failed',error_code='quota_exhausted' WHERE generation=$1")
                .bind(args.generation).execute(&mut *tx).await?;
            crate::catalog::flows::settled(&mut tx, args.generation).await?;
        }
        tx.commit().await?;
        return Ok(Start::Stop);
    }
    if let Some(aid) = &aid {
        sqlx::query(
            "INSERT INTO anidb_answer(aid) VALUES($1::bigint)
             ON CONFLICT(aid) DO UPDATE SET requested_at=now(), body=NULL",
        )
        .bind(aid)
        .execute(&mut *tx)
        .await?;
    }
    // The provider's next start moves with the claim, in one statement.
    sqlx::query(
        "WITH spaced AS (
            UPDATE provider_gate SET next_start=clock_timestamp()+$3*interval '1 millisecond'
            WHERE provider=$2 AND $4
         )
         UPDATE source_record SET state='running', attempts=attempts+1,
            lease_until=now()+interval '45 seconds' WHERE generation=$1",
    )
    .bind(args.generation)
    .bind(&row.key.provider)
    .bind(interval as f64)
    .bind(!local)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Start::Claimed(row.key, row.attempts + 1, row.continuation))
}

pub async fn fetch(
    provider: Provider,
    pool: PgPool,
    ctx: WorkContext,
    job: Job<FetchSource>,
) -> Result<WorkOutcome> {
    // Wait once for a short delay without holding a database connection. Park long delays behind the provider gate.
    let mut cached = mirror(&pool, &job.args).await?;
    if cached.is_none() {
        cached = kept(&pool, &job.args).await?;
    }
    let key_hint = cached.as_ref().map(|(key, _)| key);
    let mut start = claim(&pool, &job.args, key_hint).await?;
    if let Start::Wait(delay) = start
        && delay <= Duration::from_millis(1500)
    {
        tokio::time::sleep(delay).await;
        start = claim(&pool, &job.args, key_hint).await?;
    }
    let (key, attempt, continuation) = match start {
        Start::Stop => return Ok(WorkOutcome::Complete),
        Start::Wait(_) => {
            let mut tx = begin_postgres(&pool).await?;
            sqlx::query("UPDATE source_record SET deferred=true WHERE generation=$1 AND attempts=$2 AND state='queued'")
                .bind(job.args.generation).bind(job.args.previous_attempts).execute(&mut *tx).await?;
            ctx.job_complete_tx(&mut tx).await?;
            tx.commit().await?;
            return Ok(WorkOutcome::Complete);
        }
        Start::Claimed(key, attempt, next) => (key, attempt, next),
    };
    let outcome = match cached {
        Some((_, reply)) => reply,
        None => {
            provider
                .load(&pool, &key, continuation.as_deref(), attempt)
                .await
        }
    };
    let found = matches!(outcome.outcome, Outcome::Found(_));
    // A ban closes the gate with everything that waits for it, so it keeps
    // the slot until then.
    if !matches!(outcome.outcome, Outcome::Banned(_)) {
        throttle(&pool, &key, &outcome).await?;
        answered(&pool, job.args.generation, attempt).await?;
    }
    if let Err(error) = finish(&pool, &ctx, &key, job.args.generation, attempt, outcome).await {
        // The lease then runs out, and the source reads only as expired.
        tracing::warn!(provider = %key.provider, kind = %key.kind, external = %key.external, "could not save a source reply: {error:#}");
        return Err(error);
    }
    if found
        && let Err(error) = provider
            .reconcile_suggestions(&pool, &key, job.args.generation)
            .await
    {
        tracing::warn!(%error,"could not enrich suggestions");
    }
    Ok(WorkOutcome::Complete)
}

/// Apply what an answer says about the provider. It comes before the slot is
/// free, so no other request starts inside a cooldown. It commits on its own,
/// because a gate row held across a publication would stall every claim.
async fn throttle(pool: &PgPool, key: &SourceKey, reply: &super::provider::Reply) -> Result<()> {
    let delay = match &reply.outcome {
        Outcome::Limited(seconds) | Outcome::Parked(_, seconds) => Some(*seconds),
        _ => reply.hold,
    };
    if let Some(seconds) = delay {
        sqlx::query(
            "UPDATE provider_gate SET next_start=greatest(next_start,now()+make_interval(secs=>$1)),
              blocked_until=greatest(blocked_until,now()+make_interval(secs=>$1)) WHERE provider=$2",
        )
        .bind(seconds as f64)
        .bind(&key.provider)
        .execute(pool)
        .await?;
    } else if matches!(reply.outcome, Outcome::Unauthorized) {
        sqlx::query("UPDATE provider_gate SET paused=true WHERE provider=$1")
            .bind(&key.provider)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Free the provider's slot. The source stays running until its answer is
/// published, so it is not asked again meanwhile and answers for it keep
/// their order. A lease that runs out now asks again.
async fn answered(pool: &PgPool, generation: Uuid, attempt: i32) -> Result<()> {
    sqlx::query(
        "UPDATE source_record SET deferred=true,lease_until=now()+interval '2 minutes'
         WHERE generation=$1 AND attempts=$2 AND state='running' AND lease_until>clock_timestamp()",
    )
    .bind(generation)
    .bind(attempt)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finish(
    pool: &PgPool,
    ctx: &WorkContext,
    key: &SourceKey,
    generation: Uuid,
    attempt: i32,
    reply: super::provider::Reply,
) -> Result<()> {
    let super::provider::Reply { outcome, raw, .. } = reply;
    let mut tx = begin_postgres(pool).await?;
    if matches!(outcome, Outcome::Banned(_)) {
        ban(&mut tx, &key.provider).await?;
    }
    let active: Option<i64> = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM deadline-now()))::bigint FROM source_record
         WHERE generation=$1 AND attempts=$2 AND state='running' AND lease_until>clock_timestamp() AND deadline>clock_timestamp() FOR UPDATE",
    )
    .bind(generation)
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(remaining) = active else {
        // A late reply cannot publish its body, but the cooldown still
        // belongs to the provider and protects the other workers.
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query("UPDATE source_record SET deferred=false WHERE generation=$1")
        .bind(generation)
        .execute(&mut *tx)
        .await?;
    match outcome {
        Outcome::Banned(code) => {
            later(&mut tx, generation).await?;
            tracing::warn!(
                provider = %key.provider, kind = %key.kind, %generation, attempt, code,
                state = "later", "source fetch failed"
            );
        }
        Outcome::Continue(location) => {
            if attempt < 3 && remaining > 0 {
                sqlx::query("UPDATE source_record SET state='queued',lease_until=NULL,deferred=true,continuation=$2 WHERE generation=$1")
                    .bind(generation).bind(location).execute(&mut *tx).await?;
            } else {
                sqlx::query("UPDATE source_record SET state='failed',lease_until=NULL,error_code='budget_exhausted' WHERE generation=$1")
                    .bind(generation).execute(&mut *tx).await?;
            }
        }
        Outcome::Video(video) => {
            sqlx::query("UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,
                checked_at=now(),fresh_until=now()+interval '14 days',continuation=NULL,
                document=$2,revision=revision+(document IS DISTINCT FROM $2)::integer WHERE generation=$1")
                .bind(generation).bind(sqlx::types::Json(video)).execute(&mut *tx).await?;
        }
        Outcome::Previews(clips) => {
            // These signed, short-lived playback URLs must never enter a
            // projection, a durable source document or the change feed.
            sqlx::query(
                "INSERT INTO deezer_preview(generation,clips) VALUES($1,$2)
                ON CONFLICT(generation) DO UPDATE SET clips=excluded.clips",
            )
            .bind(generation)
            .bind(sqlx::types::Json(clips))
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,
                checked_at=now(),fresh_until=now()+interval '5 minutes',document='{}',revision=revision+1
                WHERE generation=$1").bind(generation).execute(&mut *tx).await?;
        }
        Outcome::Results(mut items) => {
            // Our copy of MusicBrainz says the rest again when it is read.
            if crate::catalog::served::ON && key.provider == "musicbrainz" {
                items
                    .iter_mut()
                    .for_each(crate::catalog::candidates::Choice::keep_identity);
            }
            sqlx::query(
                "UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,
                checked_at=now(),fresh_until=now()+CASE
                    WHEN provider<>'acoustid' AND jsonb_array_length($2::jsonb)=0 THEN interval '1 day'
                    WHEN provider<>'acoustid' THEN interval '7 days'
                    WHEN jsonb_array_length($2::jsonb)=0 THEN interval '7 days'
                    ELSE interval '90 days' END,document=$2,
                revision=revision+(document IS DISTINCT FROM $2)::integer WHERE generation=$1",
            )
            .bind(generation)
            .bind(sqlx::types::Json(items))
            .execute(&mut *tx)
            .await?;
        }
        Outcome::Found(payload) => {
            if !crate::catalog::publish(
                &mut tx,
                key,
                generation,
                &payload.facts,
                payload.movie.as_ref(),
            )
            .await?
            {
                sqlx::query("UPDATE source_record SET state='failed',error_code='identity_conflict',lease_until=NULL WHERE generation=$1")
                    .bind(generation).execute(&mut *tx).await?;
            } else if let Some(raw) = raw {
                crate::archive::capture(&mut tx, generation, &raw).await?;
            }
        }
        Outcome::Missing => {
            sqlx::query(
                "UPDATE source_record SET state='missing',lease_until=NULL,
                error_code='not_found',fresh_until=now()+interval '24 hours' WHERE generation=$1",
            )
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        }
        failure => {
            let reason = match &failure {
                Outcome::Invalid(reason) => Some(reason.clone()),
                _ => None,
            };
            let (code, delay) = match failure {
                Outcome::Transient => (
                    "upstream_unavailable",
                    Some(if attempt == 1 { 15 } else { 120 }),
                ),
                Outcome::Limited(secs) => ("rate_limited", Some(secs)),
                Outcome::Parked(code, _) => (code, None),
                Outcome::Unauthorized => ("credentials_rejected", None),
                Outcome::Disabled => ("provider_disabled", None),
                Outcome::Invalid(_) => ("invalid_response", None),
                Outcome::IdentityConflict => ("identity_conflict", None),
                _ => unreachable!(),
            };
            let mut state = "failed";
            if let Some(delay) = delay
                && !matches!(key.kind.as_str(), "album_preview" | "track_video")
                && attempt < 3
                && (delay as i64) < remaining
            {
                let scheduled = Timestamp::now().checked_add(Duration::from_secs(delay))?;
                ctx.client()
                    .context("missing worker client")?
                    .insert(FetchSource {
                        generation,
                        previous_attempts: attempt,
                    })
                    .opts(
                        InsertOpts::default()
                            .with_max_attempts(1)
                            .with_scheduled_at(scheduled),
                    )
                    .tx(&mut tx)
                    .await?;
                state = "queued";
            }
            sqlx::query(
                "UPDATE source_record SET state=$2,error_code=$3,lease_until=NULL WHERE generation=$1",
            )
            .bind(generation)
            .bind(state)
            .bind(code)
            .execute(&mut *tx)
            .await?;
            tracing::warn!(
                provider = %key.provider, kind = %key.kind, %generation, attempt, code,
                reason = reason.as_deref(), state, "source fetch failed"
            );
        }
    }
    crate::catalog::flows::settled(&mut tx, generation).await?;
    if key.provider == "acoustid" {
        sqlx::query(
            "DELETE FROM fingerprint_input WHERE generation=$1
           AND EXISTS(SELECT 1 FROM source_record WHERE generation=$1 AND state<>'queued')",
        )
        .bind(generation)
        .execute(&mut *tx)
        .await?;
    }
    ctx.job_complete_tx(&mut tx).await?;
    tx.commit().await?;
    crate::archive::catalog::drain(pool).await?;
    Ok(())
}

// The partial index limits this to outstanding work. Never start a new generation
// after a crash. A stale delivery can no longer publish over an operator retry.
pub async fn park_abandoned(pool: &PgPool) -> Result<()> {
    // An answer that was never published is asked for again.
    sqlx::query(
        "UPDATE source_record SET state='queued',lease_until=NULL
         WHERE state='running' AND deferred AND lease_until<=now() AND deadline>now()
           AND attempts<3",
    )
    .execute(pool)
    .await?;
    for _ in 0..500 {
        let mut tx = pool.begin().await?;
        let Some(generation)=sqlx::query_scalar(
            "UPDATE source_record SET state='failed',lease_until=NULL,
              error_code=CASE WHEN provider=ANY($1) AND state='queued' AND entity_id IS NOT NULL
                  AND revision=0 THEN 'later' ELSE 'expired' END
              WHERE generation=(SELECT generation FROM source_record WHERE state IN ('queued','running')
              AND (lease_until<=now() OR deadline<=now()) LIMIT 1 FOR UPDATE SKIP LOCKED)
              RETURNING generation")
            .bind(PUT_OFF.map(|(name, _)| name).to_vec())
            .fetch_optional(&mut *tx).await? else {break};
        crate::catalog::flows::settled(&mut tx, generation).await?;
        tx.commit().await?;
    }
    crate::catalog::flows::cleanup(pool).await?;
    sqlx::query("DELETE FROM source_record WHERE generation IN (
        SELECT generation FROM source_record WHERE kind='track_video' AND provider='youtube'
        AND ((state IN ('ready','missing') AND fresh_until<=now()) OR (state='failed' AND deadline<=now()))
        ORDER BY deadline LIMIT 500 FOR UPDATE SKIP LOCKED)")
        .execute(pool).await?;
    // Preview failures stay parked briefly. An expired request or a lost
    // unlogged cache after a crash can be retried on the next explicit click.
    sqlx::query("DELETE FROM source_record WHERE generation IN (
        SELECT s.generation FROM source_record s WHERE s.kind='album_preview' AND s.provider='deezer'
        AND ((s.state='ready' AND (s.fresh_until<=now() OR
             NOT EXISTS(SELECT FROM deezer_preview p WHERE p.generation=s.generation)))
          OR (s.state IN ('failed','missing') AND s.deadline<=now()))
        ORDER BY s.deadline LIMIT 500 FOR UPDATE SKIP LOCKED)")
        .execute(pool).await?;
    sqlx::query("DELETE FROM fingerprint_input WHERE expires<=now()")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM candidate WHERE token IN (SELECT token FROM candidate WHERE expires<=now() ORDER BY expires LIMIT 500)").execute(pool).await?;
    Ok(())
}

// Ask again for what was put off, one at a time.
async fn requeue(tx: &mut crate::catalog::Tx<'_>) -> Result<()> {
    for (provider, pause) in PUT_OFF {
        let open: Option<String> = sqlx::query_scalar(
            "SELECT g.provider FROM provider_gate g
             WHERE g.provider=$1 AND g.automatic AND NOT g.paused AND g.next_start<=now()
               AND g.requeue_after<=now() AND coalesce(g.banned_until<=now(),true)
               AND coalesce((SELECT remaining>0 FROM provider_usage u WHERE u.provider=g.provider),true)
             FOR NO KEY UPDATE SKIP LOCKED",
        )
        .bind(provider)
        .fetch_optional(&mut **tx)
        .await?;
        if open.is_none() {
            continue;
        }
        sqlx::query(
            "UPDATE source_record SET state='queued',deferred=true,attempts=0,error_code=NULL,
                continuation=NULL,deadline=now()+interval '15 minutes'
             WHERE generation=(SELECT s.generation FROM source_record s
                WHERE s.provider=$1 AND s.state='failed' AND s.error_code='later'
                  AND NOT (s.provider='anidb' AND EXISTS (SELECT FROM anidb_answer a
                      WHERE a.aid::text=split_part(s.external,'/',2) AND a.body IS NULL
                        AND a.requested_at>now()-interval '24 hours'))
                ORDER BY s.deadline LIMIT 1 FOR UPDATE SKIP LOCKED)",
        )
        .bind(provider)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE provider_gate SET requeue_after=now()+make_interval(secs=>$2) WHERE provider=$1",
        )
        .bind(provider)
        .bind(f64::from(pause))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

// Long cooldowns wait in the indexed admission set. A paused provider consumes
// no new River jobs. Dispatch at most one waiting source per open provider.
pub async fn dispatch(pool: &PgPool, jobs: &riverqueue::Client) -> Result<Duration> {
    let mut tx = begin_postgres(pool).await?;
    requeue(&mut tx).await?;
    let local = crate::musicbrainz::read_enabled();
    // The site's cooldown and spacing do not apply to our own copy.
    let mut rows: Vec<(Uuid, i32)> = if local {
        sqlx::query_as(
            "SELECT generation,attempts FROM source_record
             WHERE provider='musicbrainz' AND state='queued' AND deferred AND deadline>now()
               AND starts_with(kind,'search_')
             ORDER BY deadline LIMIT 8 FOR UPDATE SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    let provided: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT s.generation,s.attempts FROM provider_gate g
         CROSS JOIN LATERAL (
           SELECT generation,attempts,deadline,
             provider='musicbrainz' AND starts_with(kind,'search_') AS search
           FROM source_record r
           WHERE r.provider=g.provider AND state='queued' AND deferred AND deadline>now()
             AND NOT ($1 AND provider='musicbrainz' AND starts_with(kind,'search_'))
           ORDER BY search,deadline LIMIT 1 FOR UPDATE SKIP LOCKED
         ) s WHERE NOT g.paused AND g.next_start<=now()
         AND NOT EXISTS (SELECT FROM source_record a WHERE a.provider=g.provider
            AND a.state='queued' AND NOT a.deferred AND a.attempts=0 AND a.deadline>now()
            AND CASE WHEN a.provider='musicbrainz' AND starts_with(a.kind,'search_')
              THEN s.search AND a.deadline<=s.deadline
              ELSE s.search OR a.deadline<=s.deadline END)
         AND (SELECT count(*) FROM source_record a WHERE a.state='running' AND NOT a.deferred
              AND a.provider=g.provider)<g.slots
         AND (SELECT count(*) FROM source_record a WHERE a.state='running' AND a.deferred
              AND a.provider=g.provider)<$2
         ORDER BY g.next_start LIMIT 4 FOR NO KEY UPDATE OF g SKIP LOCKED",
    )
    .bind(local)
    .bind(PUBLISHING_EACH)
    .fetch_all(&mut *tx)
    .await?;
    rows.extend(provided);
    for (generation, previous_attempts) in rows {
        sqlx::query("UPDATE source_record SET deferred=false WHERE generation=$1")
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        jobs.insert(FetchSource {
            generation,
            previous_attempts,
        })
        .opts(InsertOpts::default().with_max_attempts(1))
        .tx(&mut tx)
        .await?;
    }
    // Sleep until a provider can make progress. Bound the wake rate while
    // workers claim newly dispatched jobs and retain the idle cadence.
    let wait_ms: i64 = sqlx::query_scalar(
        "SELECT coalesce(ceil(extract(epoch FROM min(g.next_start)-clock_timestamp())*1000)::bigint,3000)
         FROM provider_gate g WHERE NOT g.paused AND EXISTS (
            SELECT FROM source_record r WHERE r.provider=g.provider AND r.state='queued'
              AND r.deferred AND r.deadline>now()
         )",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Duration::from_millis(wait_ms.clamp(250, 3000) as u64))
}
