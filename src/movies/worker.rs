//! Send what waits in `sources`: admission by each provider's speed, slots and
//! budget, then the request, then the answer and everything that follows it.

use std::hash::{Hash, Hasher};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::turns::{Next, Turns};
use super::{Outcome, Provider, SourceKey, provider::Reply, video::Video};
use crate::{
    catalog::{
        enrichment, flows,
        model::{Facts, Link},
        more,
    },
    items,
    sources::{self, Finish},
};

/// Requests that may run at once, over all providers. Each provider has its own
/// slots and spacing below this.
const WORKERS: usize = 16;
/// Tries for one demand.
const ATTEMPTS: i16 = 3;

#[derive(Debug, Clone, sqlx::FromRow)]
struct Claim {
    id: i32,
    item_id: Option<i32>,
    provider: String,
    section: String,
    key: String,
    language: String,
    attempts: i16,
}

impl Claim {
    fn address(&self) -> SourceKey {
        SourceKey::new(&self.provider, &self.section, &self.key, &self.language)
    }
}

/// Claim one source of a provider that may be asked now. It is one statement:
/// the provider's row is the only lock that two workers share, and only for as
/// long as the statement runs.
macro_rules! admit {
    ($which:literal) => {
        concat!(
            "WITH candidate AS (
                SELECT id FROM sources WHERE provider=$1 AND state='waiting' AND ",
            $which,
            " ORDER BY retry_at LIMIT 1 FOR UPDATE SKIP LOCKED
             ), gate AS (
                UPDATE providers p
                SET next_start_at=now()+p.interval_ms*interval '1 millisecond'
                WHERE p.provider=$1 AND NOT p.paused AND p.next_start_at<=now()
                  AND (p.blocked_until IS NULL OR p.blocked_until<=now())
                  AND EXISTS(SELECT FROM candidate)
                  AND (SELECT count(*) FROM sources r WHERE r.provider=$1
                       AND r.state='running' AND r.lease_until>now()) < p.slots
                  AND NOT EXISTS(SELECT FROM provider_budgets b WHERE b.provider=$1
                       AND b.allowance <= (SELECT coalesce(sum(c.count),0) FROM provider_charges c
                            WHERE c.provider=$1 AND c.started_at >= CASE b.period
                              WHEN 'rolling_day' THEN now()-interval '24 hours'
                              ELSE date_trunc('month',now(),'UTC') END))
                RETURNING p.provider
             ), started AS (
                INSERT INTO provider_activity(provider,starts) SELECT provider,1 FROM gate
                ON CONFLICT(provider,day) DO UPDATE SET starts=provider_activity.starts+1
             ), charge AS (
                INSERT INTO provider_charges(provider,started_at)
                SELECT b.provider,CASE b.period
                    WHEN 'utc_month' THEN date_trunc('month',now(),'UTC') ELSE now() END
                FROM provider_budgets b JOIN gate g ON g.provider=b.provider LIMIT 1
                ON CONFLICT(provider,started_at) DO UPDATE SET count=provider_charges.count+1
             )
             UPDATE sources s SET state='running',attempts=least(s.attempts+1,100),
                lease_until=now()+interval '60 seconds'
             FROM candidate c, gate g WHERE s.id=c.id
             RETURNING s.id,s.item_id,s.provider,s.section,s.key,
                coalesce((SELECT code FROM terms t WHERE t.id=s.language_id),'und') AS language,
                s.attempts"
        )
    };
}

/// Claim what no lookup waits for, such as a renewal or the read of a visitor.
async fn admit_background(pool: &PgPool, provider: &str) -> sqlx::Result<Option<Claim>> {
    sqlx::query_as(admit!(
        "retry_at<=now() AND NOT EXISTS(SELECT FROM lookup_sections w JOIN lookups l ON l.id=w.lookup_id
                        WHERE w.source_id=sources.id AND l.state='pending')"
    ))
    .bind(provider)
    .fetch_optional(pool)
    .await
}

async fn admit(pool: &PgPool, provider: &str, only: Option<i32>) -> sqlx::Result<Option<Claim>> {
    match only {
        None => {
            sqlx::query_as(admit!("retry_at<=now()"))
                .bind(provider)
                .fetch_optional(pool)
                .await
        }
        Some(id) => {
            sqlx::query_as(admit!("id=$2 AND retry_at<=now()"))
                .bind(provider)
                .bind(id)
                .fetch_optional(pool)
                .await
        }
    }
}

/// An album import can put tens of thousands of rows at the same time.
/// When no receipt is waiting, reserve one turn in eight for artists and
/// one for songs. An empty section returns its turn to the oldest due row.
async fn audio_turn(pool: &PgPool, turn: u8) -> sqlx::Result<Option<Claim>> {
    let section = match turn {
        0 => "artist",
        4 => "song",
        _ => return admit(pool, "audiodb", None).await,
    };
    let picked = sqlx::query_as(admit!("retry_at<=now() AND section=$2"))
        .bind("audiodb")
        .bind(section)
        .fetch_optional(pool)
        .await?;
    if picked.is_some() {
        return Ok(picked);
    }
    admit(pool, "audiodb", None).await
}

/// The longest that a claim waits to send its next request.
const PATIENCE: Duration = Duration::from_secs(30);

/// Wait for the provider's next start and take it, for a request that no claim
/// covers. False when it is paused, off, or resting for longer than `patience`.
pub(crate) async fn turn(pool: &PgPool, provider: &str, patience: Duration) -> sqlx::Result<bool> {
    let started = Instant::now();
    loop {
        let taken = sqlx::query(
            "WITH gate AS (
               UPDATE providers SET next_start_at=clock_timestamp()+interval_ms*interval '1 millisecond'
               WHERE provider=$1 AND NOT paused AND next_start_at<=clock_timestamp()
                 AND coalesce(blocked_until<=clock_timestamp(),true) RETURNING provider)
             INSERT INTO provider_activity(provider,starts) SELECT provider,1 FROM gate
             ON CONFLICT(provider,day) DO UPDATE SET starts=provider_activity.starts+1",
        )
        .bind(provider)
        .execute(pool)
        .await?
        .rows_affected();
        if taken > 0 {
            return Ok(true);
        }
        let wait: Option<f64> = sqlx::query_scalar(
            "SELECT CASE WHEN paused OR blocked_until='infinity' THEN NULL
               ELSE extract(epoch FROM greatest(next_start_at,coalesce(blocked_until,next_start_at))
                 -clock_timestamp())::float8 END
             FROM providers WHERE provider=$1",
        )
        .bind(provider)
        .fetch_optional(pool)
        .await?
        .flatten();
        match wait {
            Some(wait) if started.elapsed().as_secs_f64() + wait <= patience.as_secs_f64() => {
                tokio::time::sleep(Duration::from_secs_f64(wait.max(0.05))).await;
            }
            _ => return Ok(false),
        }
    }
}

/// Keep a provider closed for the time that it asks for.
pub(super) async fn rest(
    pool: &PgPool,
    provider: &str,
    seconds: u64,
    reason: &str,
    // It refused again after a rest: the same stop goes on.
    again: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE providers SET next_start_at=greatest(next_start_at,now()+make_interval(secs=>$2)),
           reason=$3,
           reason_since=CASE WHEN reason=$3 AND ($4 OR next_start_at>now()+interval '5 seconds')
             THEN reason_since ELSE now() END
         WHERE provider=$1",
    )
    .bind(provider)
    .bind(seconds as f64)
    .bind(reason)
    .bind(again)
    .execute(pool)
    .await?;
    Ok(())
}

/// Those of `served` with work that could start now. Another process may have
/// the rest, or a version that knows more of them than this one.
async fn due(pool: &PgPool, served: &[&str]) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT p.provider FROM providers p
         WHERE p.provider=ANY($1) AND NOT p.paused AND p.next_start_at<=now()
           AND (p.blocked_until IS NULL OR p.blocked_until<=now())
           AND EXISTS(SELECT FROM sources s WHERE s.provider=p.provider
                      AND s.state='waiting' AND s.retry_at<=now())",
    )
    .bind(served)
    .fetch_all(pool)
    .await
}

/// Admit and send until stopped. Requests in progress finish first.
pub async fn run(pool: PgPool, provider: Provider, stop: CancellationToken) -> Result<()> {
    let mut running = JoinSet::new();
    let mut turns = Turns::default();
    let mut audio = 0;
    let served: Vec<&str> = provider
        .served()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    while !stop.is_cancelled() {
        while running.try_join_next().is_some() {}
        let mut started = false;
        match due(&pool, &served).await {
            Ok(providers) => {
                for name in providers {
                    if running.len() >= WORKERS {
                        break;
                    }
                    let next = turns.next(&pool, &name).await;
                    let claim = match next {
                        Ok(Next::Any) if name == "audiodb" => {
                            let picked = audio_turn(&pool, audio).await;
                            if matches!(picked, Ok(Some(_))) {
                                audio = (audio + 1) % 8;
                            }
                            picked
                        }
                        Ok(Next::Any) => admit(&pool, &name, None).await,
                        Ok(Next::Background) => admit_background(&pool, &name).await,
                        Ok(Next::Source(id)) => admit(&pool, &name, Some(id)).await,
                        Err(error) => Err(error),
                    };
                    match claim {
                        Ok(Some(claim)) => {
                            started = true;
                            let (pool, provider) = (pool.clone(), provider.clone());
                            running.spawn(async move {
                                execute(&pool, &provider, claim).await;
                            });
                        }
                        Ok(None) => {}
                        Err(error) => tracing::warn!(provider = %name, %error, "admission failed"),
                    }
                }
            }
            Err(error) => tracing::error!(%error, "could not look for waiting sources"),
        }
        if !started {
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }
    while running.join_next().await.is_some() {}
    Ok(())
}

/// The seconds to stay away, for the first ban and for each repeated one.
fn backoff(provider: &str, bans: i32) -> i64 {
    // AniDB lifts a ban after about a day. A daily limit resets sooner.
    let (first, longest) = match provider {
        "anidb" => (24 * 3600, 7 * 24 * 3600),
        _ => (6 * 3600, 24 * 3600),
    };
    (first << (bans - 1).clamp(0, 8)).min(longest)
}

async fn execute(pool: &PgPool, provider: &Provider, claim: Claim) {
    if more::for_job(&claim.provider, &claim.section).is_some() {
        let job = more::Job {
            source: claim.id,
            attempts: claim.attempts,
            provider: claim.provider,
            section: claim.section,
            key: claim.key,
        };
        let work = more::work(pool, provider, &job);
        let done = tokio::time::timeout(Duration::from_secs(90), work).await;
        if let Err(error) = done.map_err(anyhow::Error::from).and_then(|r| r) {
            tracing::warn!(provider = %job.provider, source = job.source,
                "could not save a provider answer: {error:#}");
        }
        return;
    }
    let key = claim.address();
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        let mut reply = provider.load(pool, &key, None, claim.attempts.into()).await;
        // A redirect or a second step is another request, spaced like the first.
        for _ in 0..2 {
            let Outcome::Continue(next) = &reply.outcome else {
                break;
            };
            let continuation = next.clone();
            throttle(pool, &claim, &reply).await?;
            if !turn(pool, &key.provider, PATIENCE).await? {
                // It is closed now. The claim asks again from the start.
                reply.outcome = Outcome::Limited(PATIENCE.as_secs());
                return settle(pool, &claim, reply, false).await;
            }
            reply = provider
                .load(pool, &key, continuation.as_deref(), claim.attempts.into())
                .await;
        }
        let closed = throttle(pool, &claim, &reply).await?;
        settle(pool, &claim, reply, closed).await
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    if let Err(error) = result {
        // The lease runs out, and the sweep asks again.
        tracing::warn!(provider = %key.provider, section = %key.kind, key = %key.external,
            "could not save a provider answer: {error:#}");
        // Few video searches are allowed in a day, and a visitor waits for this
        // one. Say that it failed rather than search again.
        if key.provider == "youtube"
            && let Err(error) = sqlx::query(
                "UPDATE sources SET state='failed',error='not_saved',checked_at=now(),
                    retry_at=NULL,lease_until=NULL WHERE id=$1 AND state='running'",
            )
            .bind(claim.id)
            .execute(pool)
            .await
        {
            tracing::warn!("could not end a video search: {error:#}");
        }
    }
}

/// This many different requests refused in a row mean the provider, not them.
const REFUSALS: usize = 3;

/// Count a refusal by a provider without a key, or forget them after an answer.
/// Once the provider refuses everything, returns the seconds to stay away, and
/// whether it did so before: five minutes, then twice as long each time, up to
/// six hours.
fn refusals(provider: &str, source: i32, outcome: &Outcome) -> Option<(u64, bool)> {
    static SEEN: LazyLock<Mutex<HashMap<String, (HashSet<i32>, u32)>>> =
        LazyLock::new(Mutex::default);
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    match outcome {
        Outcome::Denied(_) => {
            let (sources, closed) = seen.entry(provider.to_owned()).or_default();
            sources.insert(source);
            if sources.len() < REFUSALS {
                return None;
            }
            *closed += 1;
            let seconds = (300 << (*closed - 1).min(7)).min(6 * 3600);
            Some((seconds, *closed > 1))
        }
        Outcome::Found(_)
        | Outcome::Results(_)
        | Outcome::Previews
        | Outcome::Video(_)
        | Outcome::Missing => {
            seen.remove(provider);
            None
        }
        _ => None,
    }
}

/// Apply what an answer says about the provider. It commits on its own, so
/// that no other request starts inside a cooldown. True when the provider
/// refuses everyone, so that the request itself is not to blame.
async fn throttle(pool: &PgPool, claim: &Claim, reply: &Reply) -> Result<bool> {
    let provider = claim.provider.as_str();
    let closed = refusals(provider, claim.id, &reply.outcome);
    if let Some((seconds, _)) = closed {
        tracing::warn!(provider, seconds, "provider refuses every request, waiting");
    }
    let delay = match &reply.outcome {
        Outcome::Denied(_) => closed.map(|(seconds, _)| seconds),
        Outcome::Limited(seconds) | Outcome::Parked(_, seconds) => Some(*seconds),
        _ => reply.hold,
    };
    if let Some(seconds) = delay {
        let reason = match reply.outcome {
            Outcome::Denied(_) => "requests_refused",
            Outcome::Parked(code, _) => code,
            _ => "rate_limited",
        };
        let again = closed.is_some_and(|(_, again)| again);
        rest(pool, provider, seconds, reason, again).await?;
    } else if matches!(reply.outcome, Outcome::Unauthorized) {
        sqlx::query(
            "UPDATE providers SET paused=true,reason='key_rejected',reason_since=now()
             WHERE provider=$1 AND NOT paused",
        )
        .bind(provider)
        .execute(pool)
        .await?;
        tracing::warn!(
            provider,
            "provider rejects our key: paused until an operator resumes it"
        );
    } else if let Outcome::Banned(_) = reply.outcome {
        let bans: Option<i32> = sqlx::query_scalar(
            "UPDATE providers SET bans=bans+1 WHERE provider=$1
               AND (blocked_until IS NULL OR blocked_until<=now()) RETURNING bans",
        )
        .bind(provider)
        .fetch_optional(pool)
        .await?;
        if let Some(bans) = bans {
            let seconds = backoff(provider, bans);
            sqlx::query(
                "UPDATE providers SET blocked_until=now()+make_interval(secs=>$2),
                   reason='banned',reason_since=now()
                 WHERE provider=$1",
            )
            .bind(provider)
            .bind(seconds as f64)
            .execute(pool)
            .await?;
            tracing::warn!(provider, bans, seconds, "provider refuses further requests");
        }
    }
    Ok(closed.is_some())
}

async fn settle(pool: &PgPool, claim: &Claim, reply: Reply, closed: bool) -> Result<()> {
    let saved = save_reply(pool, claim, &reply, closed).await;
    if !saved.as_ref().is_err_and(joined_away) {
        return saved;
    }
    // Its IDs lead to the other item now.
    let item_id = sqlx::query_scalar("SELECT item_id FROM sources WHERE id=$1")
        .bind(claim.id)
        .fetch_one(pool)
        .await?;
    let claim = Claim {
        item_id,
        ..claim.clone()
    };
    save_reply(pool, &claim, &reply, closed).await
}

/// Whether an item that the answer names was joined with another one after it
/// was found and before it was written down.
fn joined_away(error: &anyhow::Error) -> bool {
    let mut causes = error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<sqlx::Error>());
    causes.any(|cause| {
        cause
            .as_database_error()
            .is_some_and(|e| e.is_foreign_key_violation())
    })
}

async fn save_reply(pool: &PgPool, claim: &Claim, reply: &Reply, closed: bool) -> Result<()> {
    let Reply { outcome, raw, .. } = reply;
    if let Outcome::Found(payload) = outcome {
        crate::catalog::save::prepare(pool, &claim.provider, &payload.facts).await?;
    }
    if let Outcome::Results(choices) = outcome
        && let Some(body) = raw
        && let Some(key) = crate::catalog::store_search::record(&claim.address(), choices)
    {
        // Before the lookup goes on to ask for this record.
        keep_record(pool, &key, body).await?;
    }
    let mut tx = pool.begin().await?;
    // A lease that ran out means another worker owns the source now.
    let owned: Option<i16> = sqlx::query_scalar(
        "SELECT attempts FROM sources WHERE id=$1 AND state='running' AND attempts=$2 FOR UPDATE",
    )
    .bind(claim.id)
    .bind(claim.attempts)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        return Ok(());
    }
    let retry = |code: &'static str, secs: u64| {
        // A player only waits once.
        if claim.attempts < ATTEMPTS
            && !matches!(
                claim.section.as_str(),
                "album_preview" | "isrc" | "track_video"
            )
        {
            Finish::Retry(code, secs)
        } else {
            Finish::Failed(code)
        }
    };
    let wait = if claim.attempts == 1 { 15 } else { 120 };
    let mut reason = None;
    let finish = match outcome {
        Outcome::Found(payload) => {
            let changed = match raw {
                Some(body) => sources::answer(&mut tx, claim.id, body).await?,
                None => true,
            };
            let item = apply(&mut tx, claim, &payload.facts, changed).await?;
            enrichment::plan(&mut tx, item).await?;
            Finish::Ready
        }
        Outcome::Results(choices) => {
            if let Some(body) = raw {
                sources::answer(&mut tx, claim.id, body).await?;
            }
            mentions(&mut tx, &claim.address(), choices).await?;
            Finish::Ready
        }
        Outcome::Previews => {
            if let Some(body) = raw {
                sources::answer(&mut tx, claim.id, body).await?;
            }
            Finish::Ready
        }
        Outcome::Video(video) => {
            keep_video(&mut tx, claim.item_id, video).await?;
            Finish::Ready
        }
        Outcome::Missing => Finish::Missing,
        Outcome::Banned(code) => Finish::Retry(code, 6 * 3600),
        Outcome::Continue(_) => Finish::Failed("budget_exhausted"),
        Outcome::Transient => retry("upstream_unavailable", wait),
        // Several requests can be under way when the quota is used up.
        Outcome::Limited(_)
            if claim.provider == "deezer"
                && !matches!(
                    claim.section.as_str(),
                    "album_preview" | "isrc" | "track_video"
                ) =>
        {
            Finish::Refused("rate_limited")
        }
        Outcome::Limited(secs) => retry("rate_limited", *secs),
        Outcome::Parked(code, _) => Finish::Failed(code),
        Outcome::Denied(_) if closed => Finish::Refused("request_refused"),
        Outcome::Denied(status) => {
            reason = Some(format!("HTTP {status} for this request").into());
            // Refused each time while others are answered: a search goes on at
            // the next store, as after an answer that cannot be used.
            if claim.attempts < ATTEMPTS {
                retry("request_refused", 300)
            } else {
                Finish::Failed("invalid_response")
            }
        }
        Outcome::Unauthorized => Finish::Failed("credentials_rejected"),
        Outcome::Disabled => Finish::Failed("provider_disabled"),
        Outcome::Invalid(why) => {
            reason = Some(why.clone());
            Finish::Failed("invalid_response")
        }
        Outcome::IdentityConflict => Finish::Failed("identity_conflict"),
    };
    if let Finish::Failed(code) | Finish::Retry(code, _) | Finish::Refused(code) = finish {
        tracing::warn!(provider = %claim.provider, section = %claim.section,
            source = claim.id, attempt = claim.attempts, code,
            reason = reason.as_deref(), "source fetch failed");
    }
    sources::finish(&mut tx, claim.id, finish).await?;
    flows::settled(&mut tx, claim.id).await?;
    tx.commit().await?;
    Ok(())
}

/// Save the record that an answer to another question already holds, so that
/// the provider is not asked for it again.
async fn keep_record(pool: &PgPool, key: &SourceKey, body: &[u8]) -> Result<()> {
    let Outcome::Found(payload) = super::answered(body, key) else {
        return Ok(());
    };
    crate::catalog::save::prepare(pool, &key.provider, &payload.facts).await?;
    let mut tx = pool.begin().await?;
    let source = sources::request(
        &mut tx,
        None,
        &key.provider,
        &key.kind,
        &key.external,
        &key.language,
    )
    .await?;
    // One that is fresh, or that a worker has, needs nothing from here.
    let claim: Option<Claim> = sqlx::query_as(
        "UPDATE sources SET state='running',attempts=least(attempts+1,100),
            lease_until=now()+interval '60 seconds'
         WHERE id=$1 AND state='waiting'
         RETURNING id,item_id,provider,section,key,$2 AS language,attempts",
    )
    .bind(source)
    .bind(&key.language)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(claim) = claim else {
        return Ok(());
    };
    let changed = sources::answer(&mut tx, claim.id, body).await?;
    let item = apply(&mut tx, &claim, &payload.facts, changed).await?;
    enrichment::plan(&mut tx, item).await?;
    sources::finish(&mut tx, claim.id, Finish::Ready).await?;
    flows::settled(&mut tx, claim.id).await?;
    tx.commit().await?;
    Ok(())
}

/// The ID that a source was asked for, under the name that items know it by.
fn asked(key: &SourceKey) -> (&str, &str) {
    let external = key.external.as_str();
    let first = external.split('/').next().unwrap_or(external);
    match key.provider.as_str() {
        "omdb" => ("imdb", external),
        "coverart" => ("musicbrainz", external),
        "thexem" | "anime_lists" => ("tvdb", external),
        "anidb" | "mal" | "kitsu" | "anilist" if external.contains('/') => ("tvdb", first),
        "fanart" if key.kind == "movie" => ("tmdb", external),
        "fanart" if matches!(key.kind.as_str(), "tv" | "anime") => ("tvdb", external),
        "fanart" | "lastfm" | "listenbrainz" => ("musicbrainz", first),
        "tmdb" if external.ends_with("/watch/providers") => {
            let path = external.trim_end_matches("/watch/providers");
            if path.contains('/') {
                ("tmdb_order", path)
            } else {
                ("tmdb", path)
            }
        }
        "tmdb" if external.contains('/') => ("tmdb_order", external),
        "tvmaze" if external.contains(':') => external.split_once(':').unwrap_or_default(),
        provider => (provider, first),
    }
}

/// The item that an answer describes, found by its IDs or added.
async fn item(tx: &mut Transaction<'_, Postgres>, key: &SourceKey, facts: &Facts) -> Result<i32> {
    let own = asked(key);
    let mut ids: Vec<(&str, &str)> = facts
        .ids
        .iter()
        .map(|(provider, value)| (provider.as_str(), value.as_str()))
        .collect();
    if !facts.ids.contains_key(own.0) {
        ids.push(own);
    }
    // The ID that was asked counts most.
    ids.sort_by_key(|id| id.0 != own.0);
    let name = facts
        .title
        .as_deref()
        .or(facts.original_title.as_deref())
        .unwrap_or(&key.external);
    items::find_or_create(tx, &key.kind, name, &ids).await
}

/// Store the facts of an answer. An unchanged one needs no work, unless its
/// source has no item yet.
async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    claim: &Claim,
    facts: &Facts,
    changed: bool,
) -> Result<i32> {
    if let Some(item) = claim.item_id
        && !changed
    {
        return Ok(item);
    }
    let key = claim.address();
    let item = match claim.item_id {
        Some(item) => item,
        None => item(tx, &key, facts).await?,
    };
    sqlx::query("UPDATE sources SET item_id=$2 WHERE id=$1 AND item_id IS DISTINCT FROM $2")
        .bind(claim.id)
        .bind(item)
        .execute(&mut **tx)
        .await?;
    crate::catalog::save::save(tx, claim.id, item, &claim.provider, &claim.language, facts).await?;
    // The answer was kept before there was an item to note its page for.
    if claim.item_id.is_none()
        && let Some(body) = sources::body(tx, claim.id).await?
    {
        crate::catalog::pages::note(tx, claim.id, &body).await?;
    }
    // A store's record can turn out to be a MusicBrainz one and move into it.
    Ok(
        sqlx::query_scalar("SELECT item_id FROM sources WHERE id=$1")
            .bind(claim.id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// Keep what a TMDB search found as named items, so that a later search finds
/// them. Store songs become items only when they are offered or chosen.
async fn mentions(
    tx: &mut Transaction<'_, Postgres>,
    key: &SourceKey,
    choices: &[crate::catalog::candidates::Choice],
) -> Result<()> {
    if key.provider != "tmdb" {
        return Ok(());
    }
    // One statement for each kind.
    let mut kinds: BTreeMap<&str, Vec<(&str, [(&str, &str); 1], Option<&str>)>> = BTreeMap::new();
    for choice in choices {
        if let Some(id) = choice.ids.get("tmdb") {
            kinds.entry(&choice.kind).or_default().push((
                &choice.title,
                [("tmdb", id.as_str())],
                choice.date.as_deref(),
            ));
        }
    }
    let (mut ids, mut dates) = (Vec::new(), Vec::new());
    for (kind, found) in kinds {
        let wanted: Vec<(&str, &[(&str, &str)])> =
            found.iter().map(|(name, id, _)| (*name, &id[..])).collect();
        ids.extend(items::find_or_create_many(tx, kind, &wanted).await?);
        dates.extend(found.iter().map(|f| f.2));
    }
    sqlx::query(
        "UPDATE items i SET date=w.date FROM unnest($1::int[],$2::text[]) w(id,date)
         WHERE i.id=w.id AND i.date IS NULL AND w.date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'",
    )
    .bind(ids)
    .bind(dates)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn keep_video(
    tx: &mut Transaction<'_, Postgres>,
    item: Option<i32>,
    video: &Video,
) -> Result<()> {
    let item = item.context("a video search without a song")?;
    let changed = sqlx::query(
        "WITH old AS (
            DELETE FROM videos WHERE item_id=$1 AND provider='youtube' AND key<>$2
         )
         INSERT INTO videos AS v(item_id,provider,site,key,type,title)
         SELECT $1,'youtube','youtube',$2,'music video',$3
         WHERE NOT EXISTS (SELECT FROM videos WHERE item_id=$1 AND site='youtube' AND key=$2
           AND title IS NOT DISTINCT FROM $3)
         ON CONFLICT(item_id,site,key) DO UPDATE SET title=excluded.title
         WHERE v.title IS DISTINCT FROM excluded.title",
    )
    .bind(item)
    .bind(&video.video)
    .bind(&video.title)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if changed > 0 {
        items::changed(tx, item).await?;
    }
    Ok(())
}

/// Recover from lost workers, give up on lookups that waited too long and ask
/// for no more than one demand's tries.
pub async fn park_abandoned(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE sources SET lease_until=NULL,
            state=CASE WHEN attempts<$1 AND retry_at IS NOT NULL THEN 'waiting' ELSE 'failed' END,
            error=CASE WHEN attempts<$1 AND retry_at IS NOT NULL THEN error ELSE 'expired' END,
            checked_at=now()
         WHERE state='running' AND lease_until<=now()",
    )
    .bind(ATTEMPTS)
    .execute(pool)
    .await?;
    flows::expire(pool).await?;
    flows::cleanup(pool).await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Kept {
    #[sqlx(flatten)]
    claim: Claim,
    body: Vec<u8>,
}

/// The passes of a reparse. Titles come before their parts, and records that
/// carry many IDs before the ones that only attach to them.
const PASSES: [&str; 4] = [
    "s.provider='tmdb' AND s.section IN ('movie','tv','anime','person','collection')",
    "s.provider='tmdb' AND s.section NOT IN ('movie','tv','anime','person','collection')
        AND NOT starts_with(s.section,'search_')",
    "s.provider IN ('tvmaze','tvdb','musicbrainz','anime_lists','anidb')
        AND NOT starts_with(s.section,'search_')",
    "s.provider NOT IN ('tmdb','tvmaze','tvdb','musicbrainz','anime_lists','anidb','lrclib','youtube') AND NOT starts_with(s.section,'search_') AND s.section NOT IN ('album_preview','isrc')",
];

/// The Deezer ID that an artist's MusicBrainz web addresses name.
async fn address_id(pool: &PgPool, item: i32) -> Result<Option<String>> {
    let addresses: Vec<(String, String)> = sqlx::query_as(
        "SELECT url,type FROM websites
         WHERE item_id=$1 AND provider='musicbrainz' AND NOT ended",
    )
    .bind(item)
    .fetch_all(pool)
    .await?;
    let links: Vec<_> = addresses
        .into_iter()
        .map(|(title, role)| Link {
            relation: "url".into(),
            title,
            role: Some(role),
            ..Default::default()
        })
        .collect();
    Ok(crate::catalog::music::crosswalks("artist", &links).remove("deezer"))
}

/// Queue a shop's list of each artist in a file, one record ID a line, in the
/// order of the file. A list that has a fresh answer stays. Discographies are
/// only for artists that MusicBrainz does not know: it lists the rest.
pub async fn queue_artist_lists(
    pool: &PgPool,
    list: &std::path::Path,
    section: &str,
    per_minute: u32,
) -> Result<()> {
    let path = match section {
        "top_tracks" => "top",
        "discography" => "albums",
        _ => anyhow::bail!("top_tracks or discography"),
    };
    let text = tokio::fs::read_to_string(list).await?;
    let (mut read, mut queued) = (0u64, 0u64);
    for line in text.split_whitespace() {
        let uuid: uuid::Uuid = line.parse()?;
        read += 1;
        let found: Option<(i32, Option<String>)> = sqlx::query_as(
            "SELECT i.id,(SELECT e.value FROM external_ids e WHERE e.item_id=i.id
                 AND e.kind='artist' AND e.provider='deezer' ORDER BY e.value LIMIT 1)
             FROM items i WHERE i.uuid=$1 AND i.kind='artist' AND ($2<>'discography'
                 OR NOT EXISTS(SELECT FROM musicbrainz_records m WHERE m.item_id=i.id))",
        )
        .bind(uuid)
        .bind(section)
        .fetch_optional(pool)
        .await?;
        let Some((item, mut id)) = found else {
            continue;
        };
        // An artist whose shop page MusicBrainz names has that ID, as the
        // document says, with or without a row for it.
        if id.is_none() {
            id = address_id(pool, item).await?;
        }
        let Some(id) = id else { continue };
        let mut tx = pool.begin().await?;
        let key = format!("{id}/{path}");
        let source = sources::request(&mut tx, Some(item), "deezer", "artist", &key, "und").await?;
        let waiting: bool = sqlx::query_scalar("SELECT state='waiting' FROM sources WHERE id=$1")
            .bind(source)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        if waiting {
            queued += 1;
            tokio::time::sleep(std::time::Duration::from_secs(60) / per_minute).await;
            if queued % 500 == 0 {
                println!("{read} artists read · {queued} lists queued");
            }
        }
    }
    println!("done: {read} artists read · {queued} lists queued");
    Ok(())
}

/// Write a change row for each typed store release, or for every record of a
/// list, a tenth of a minute's share at a time. A told record is newer than
/// `before`, so a run that stopped goes on where it was.
pub async fn announce_release_types(
    pool: &PgPool,
    before: &str,
    list: Option<&std::path::Path>,
    limit: Option<i64>,
    per_minute: i64,
) -> Result<()> {
    let listed = match list {
        Some(path) => Some(
            tokio::fs::read_to_string(path)
                .await?
                .split_whitespace()
                .map(str::parse)
                .collect::<std::result::Result<Vec<uuid::Uuid>, _>>()?,
        ),
        None => None,
    };
    let (mut after, mut told) = (0i32, 0i64);
    let started = std::time::Instant::now();
    loop {
        let share = (per_minute / 10).min(limit.map_or(i64::MAX, |limit| limit - told));
        if share == 0 {
            break;
        }
        let ids: Vec<i32> = sqlx::query_scalar(if listed.is_some() {
            "SELECT i.id FROM items i
                 WHERE i.id>$1 AND i.changed_at<$2::timestamptz AND i.uuid=ANY($3)
                 ORDER BY i.id LIMIT $4"
        } else {
            "SELECT r.item_id FROM releases r JOIN items i ON i.id=r.item_id
                 WHERE r.item_id>$1 AND r.type_id IS NOT NULL AND r.album_id IS NULL
                   AND i.changed_at<$2::timestamptz AND $3::uuid[] IS NULL
                 ORDER BY r.item_id LIMIT $4"
        })
        .bind(after)
        .bind(before)
        .bind(&listed)
        .bind(share)
        .fetch_all(pool)
        .await?;
        let Some(&last) = ids.last() else {
            break;
        };
        let mut tx = pool.begin().await?;
        crate::items::changed_many(&mut tx, &ids).await?;
        tx.commit().await?;
        after = last;
        told += i64::try_from(ids.len())?;
        let rate = told as f64 * 60.0 / started.elapsed().as_secs_f64().max(6.0);
        println!("{told} releases told · through item {after} · {rate:.0} a minute");
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    }
    println!("{told} releases told");
    Ok(())
}

/// Fill the type of store releases from the kept answers of the stores. Nothing
/// else is changed, no provider is asked, and what is known is kept.
pub async fn release_types(pool: &PgPool) -> Result<()> {
    use crate::catalog::save::store_type;
    // Answers are large; a batch of releases stays far under 2,000.
    const ANSWERS: i64 = 100;
    const RELEASES: usize = 2000;
    let mut unread = 0u64;
    for provider in ["deezer", "apple"] {
        let (mut after, mut filled) = (0i32, 0u64);
        // What the answers say of each release; None where they differ.
        let mut told = std::collections::BTreeMap::<String, Option<&str>>::new();
        loop {
            let rows: Vec<Kept> = sqlx::query_as(
                "SELECT s.id,s.item_id,s.provider,s.section,s.key,
                    coalesce(t.code,'und') AS language,s.attempts,a.body
                 FROM sources s JOIN answers a ON a.source_id=s.id
                 LEFT JOIN terms t ON t.id=s.language_id
                 WHERE s.id>$1 AND s.provider=$2 ORDER BY s.id LIMIT $3",
            )
            .bind(after)
            .bind(provider)
            .bind(ANSWERS)
            .fetch_all(pool)
            .await?;
            let Some(last) = rows.last() else { break };
            after = last.claim.id;
            let mut said = Vec::new();
            for row in &rows {
                let Ok(body) = sources::unpack(&row.body) else {
                    unread += 1;
                    continue;
                };
                let Outcome::Found(payload) = super::answered(&body, &row.claim.address()) else {
                    continue;
                };
                let facts = &payload.facts;
                // Artists' lists of releases, and pages that name a release.
                for link in facts
                    .links
                    .iter()
                    .filter(|l| matches!(l.relation.as_str(), "store_release" | "release"))
                {
                    let Some(target) = &link.target else { continue };
                    if let Some(name) = store_type(&link.title, link.role.as_deref()) {
                        said.push((target.value.clone(), name));
                    }
                }
                // The answer of a release about itself.
                if let Some(own) = facts.release_type.as_deref()
                    && let Some(name) = store_type(facts.title.as_deref().unwrap_or(""), Some(own))
                {
                    said.push((row.claim.key.clone(), name));
                }
            }
            for (value, name) in said {
                let kept = told.entry(value).or_insert(Some(name));
                if *kept != Some(name) {
                    *kept = None;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            println!(
                "{provider} · through source {after} · {} releases told",
                told.len()
            );
        }
        let disputed = told.values().filter(|name| name.is_none()).count();
        let agreed: Vec<(&str, &str)> = told
            .iter()
            .filter_map(|(value, name)| Some((value.as_str(), (*name)?)))
            .collect();
        for batch in agreed.chunks(RELEASES) {
            let (values, names): (Vec<&str>, Vec<&str>) = batch.iter().copied().unzip();
            filled += sqlx::query(
                "UPDATE releases r SET type_id=t.id
                 FROM unnest($1::text[],$2::text[]) u(value,name), external_ids x, terms t
                 WHERE x.provider=$3 AND x.value=u.value AND x.kind='release'
                   AND r.item_id=x.item_id AND r.album_id IS NULL AND r.type_id IS NULL
                   AND t.family='album type' AND t.name=u.name",
            )
            .bind(values)
            .bind(names)
            .bind(provider)
            .execute(pool)
            .await?
            .rows_affected();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        println!("{provider}: {disputed} releases are told two types and got none");
        let empty: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM external_ids x JOIN releases r ON r.item_id=x.item_id
             WHERE x.provider=$1 AND x.kind='release' AND r.album_id IS NULL AND r.type_id IS NULL",
        )
        .bind(provider)
        .fetch_one(pool)
        .await?;
        println!("{provider}: {filled} filled, {empty} store releases without a type");
    }
    println!("{unread} kept answers could not be unpacked");
    Ok(())
}

/// Parse the kept answers again and save them. No provider is asked.
pub async fn reparse(
    pool: &PgPool,
    provider: Option<&str>,
    limit: Option<i64>,
    items: &[i32],
) -> Result<()> {
    const BATCH: i64 = 1000;
    const AT_ONCE: usize = 16;
    let started = Instant::now();
    let mut left = limit.unwrap_or(i64::MAX);
    let [mut saved, mut skipped, mut failed] = [0u64; 3];
    for (number, pass) in PASSES.iter().enumerate() {
        let mut after = 0;
        while left > 0 {
            let rows: Vec<Kept> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT s.id,s.item_id,s.provider,s.section,s.key,
                    coalesce(t.code,'und') AS language,s.attempts,a.body
                 FROM sources s JOIN answers a ON a.source_id=s.id
                 LEFT JOIN terms t ON t.id=s.language_id
                 WHERE s.id>$1 AND ($2::text IS NULL OR s.provider=$2)
                   AND ($4::int[]='{{}}' OR s.item_id=ANY($4)) AND {pass}
                 ORDER BY s.id LIMIT $3"
            )))
            .bind(after)
            .bind(provider)
            .bind(BATCH.min(left))
            .bind(items)
            .fetch_all(pool)
            .await?;
            let Some(last) = rows.last() else { break };
            after = last.claim.id;
            left -= rows.len() as i64;
            let rows = Arc::new(rows);
            let mut tasks = JoinSet::new();
            for worker in 0..AT_ONCE {
                let (pool, rows) = (pool.clone(), rows.clone());
                tasks.spawn(async move {
                    let mut counts = [0u64; 3];
                    // One worker takes all parts of a series, which share rows.
                    let mine = |row: &&Kept| {
                        let mut hash = std::hash::DefaultHasher::new();
                        let key = &row.claim.key;
                        key.split('/').next().unwrap_or(key).hash(&mut hash);
                        hash.finish() as usize % AT_ONCE == worker
                    };
                    for row in rows.iter().filter(mine) {
                        match again(&pool, row).await {
                            Ok(true) => counts[0] += 1,
                            Ok(false) => counts[1] += 1,
                            Err(error) => {
                                counts[2] += 1;
                                tracing::warn!(source = row.claim.id,
                                    provider = %row.claim.provider, "{error:#}");
                            }
                        }
                    }
                    counts
                });
            }
            while let Some(counts) = tasks.join_next().await {
                let counts = counts?;
                saved += counts[0];
                skipped += counts[1];
                failed += counts[2];
            }
            println!(
                "pass {}/{} · through source {after} · {saved} saved · {skipped} not read · {failed} failed · {:.0} s",
                number + 1,
                PASSES.len(),
                started.elapsed().as_secs_f32()
            );
        }
    }
    Ok(())
}

/// Parse the kept answer of one source again and save it.
pub async fn reapply(pool: &PgPool, source: i32) -> Result<bool> {
    let row: Kept = sqlx::query_as(
        "SELECT s.id,s.item_id,s.provider,s.section,s.key,
            coalesce(t.code,'und') AS language,s.attempts,a.body
         FROM sources s JOIN answers a ON a.source_id=s.id
         LEFT JOIN terms t ON t.id=s.language_id WHERE s.id=$1",
    )
    .bind(source)
    .fetch_one(pool)
    .await?;
    again(pool, &row).await
}

/// Read the kept shop answers of releases that have no date again, so that the
/// date of the shop is noted. What stood is written to `before`.
pub async fn shop_dates(pool: &PgPool, before: &std::path::Path) -> Result<()> {
    use std::io::Write;
    let found: Vec<(i32, uuid::Uuid, String, serde_json::Value)> = sqlx::query_as(
        "SELECT s.id,i.uuid,i.title,
            (SELECT coalesce(json_agg(t),'[]')::jsonb FROM titles t
              WHERE t.item_id=i.id AND t.provider=s.provider AND t.type='main')
         FROM items i JOIN releases r ON r.item_id=i.id
         JOIN musicbrainz_records m ON m.item_id=i.id
         JOIN sources s ON s.item_id=i.id AND s.section='release'
         JOIN answers a ON a.source_id=s.id
         WHERE i.date IS NULL AND s.provider<>'musicbrainz' ORDER BY s.id",
    )
    .fetch_all(pool)
    .await?;
    let mut file = std::fs::File::create_new(before)?;
    for (_, release, title, titles) in &found {
        writeln!(file, "{release}\t{title}\t{titles}")?;
    }
    file.sync_all()?;
    let mut read = 0;
    for (source, release, ..) in &found {
        if reapply(pool, *source).await? {
            read += 1;
        } else {
            println!("{release}: the kept answer cannot be read");
        }
    }
    println!("{read} of {} kept answers read again", found.len());
    Ok(())
}

/// Give the saved pictures the votes that their kept TMDB answers hold. An
/// item whose pictures gained any is named in the change list once per answer.
pub async fn picture_votes(pool: &PgPool, limit: Option<i64>, per_minute: u32) -> Result<()> {
    let mut left = limit.unwrap_or(i64::MAX);
    let (mut after, mut read, mut changed) = (0, 0u64, 0u64);
    while left > 0 {
        let rows: Vec<(i32, i32, Vec<u8>)> = sqlx::query_as(
            "SELECT s.id,s.item_id,a.body FROM sources s JOIN answers a ON a.source_id=s.id
             WHERE s.id>$1 AND s.provider='tmdb' AND s.item_id IS NOT NULL
               AND s.section IN ('movie','tv','anime','season','anime_season')
             ORDER BY s.id LIMIT $2",
        )
        .bind(after)
        .bind(left.min(50))
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last() else { break };
        after = last.0;
        left -= rows.len() as i64;
        for (source, item, body) in &rows {
            read += 1;
            let body = sources::unpack(body)?;
            let Ok(answer) = serde_json::from_slice::<serde_json::Value>(&body) else {
                tracing::warn!(source, "a kept answer is not JSON");
                continue;
            };
            let (mut urls, mut votes, mut scores) = (Vec::new(), Vec::new(), Vec::new());
            for kind in ["posters", "backdrops", "logos"] {
                for entry in answer["images"][kind].as_array().into_iter().flatten() {
                    if let (Some(path), Some((count, score))) = (
                        entry["file_path"].as_str(),
                        crate::catalog::screen::voted("tmdb", entry),
                    ) {
                        urls.push(path.to_owned());
                        votes.push(count.min(i32::MAX as u32) as i32);
                        scores.push(score as f32);
                    }
                }
            }
            if urls.is_empty() {
                continue;
            }
            let mut tx = pool.begin().await?;
            let gained = sqlx::query(
                "UPDATE artwork a SET votes=v.votes,score=v.score
                 FROM unnest($2::text[],$3::int[],$4::real[]) v(url,votes,score)
                 WHERE a.item_id=$1 AND a.provider='tmdb' AND a.url=v.url
                   AND (a.votes,a.score) IS DISTINCT FROM (v.votes,v.score)",
            )
            .bind(item)
            .bind(&urls)
            .bind(&votes)
            .bind(&scores)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if gained > 0 {
                crate::items::changed_many(&mut tx, &[*item]).await?;
                changed += 1;
            }
            tx.commit().await?;
            if gained > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(60) / per_minute).await;
            }
        }
        println!("through source {after} · {read} read · {changed} items changed");
    }
    Ok(())
}

/// One kept answer. False when its adapter cannot read it.
async fn again(pool: &PgPool, row: &Kept) -> Result<bool> {
    let key = row.claim.address();
    let body = sources::unpack(&row.body)?;
    let Outcome::Found(payload) = super::answered(&body, &key) else {
        return Ok(false);
    };
    // Two answers about one new thing can collide. The next try finds it.
    let mut tries = 0;
    loop {
        let result = async {
            crate::catalog::save::prepare(pool, &row.claim.provider, &payload.facts).await?;
            let mut tx = pool.begin().await?;
            apply(&mut tx, &row.claim, &payload.facts, true).await?;
            sqlx::query(
                "UPDATE sources s SET state='ready',error=NULL,retry_at=NULL,
                   checked_at=a.received_at FROM answers a
                 WHERE s.id=$1 AND a.source_id=s.id",
            )
            .bind(row.claim.id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            anyhow::Ok(())
        }
        .await;
        match result {
            Ok(()) => return Ok(true),
            Err(_) if tries < 4 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(100 * tries)).await;
            }
            Err(error) => return Err(error),
        }
    }
}
