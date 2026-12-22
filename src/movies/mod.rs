pub use heya_metadata_api::{Movie, Progress, Receipt, Snapshot};
pub(crate) mod clips;
mod login;
mod provider;
pub(crate) mod video;
mod worker;

use anyhow::{Context, Result};
use riverqueue::{Client, InsertOpts, JobArgs, database::begin_postgres};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

pub use provider::Provider;
pub(crate) use worker::WORKERS;
pub use worker::{dispatch, fetch, park_abandoned};

/// The identity our AniDB allowance is tied to. Send it on every AniDB request.
pub(crate) const ANIDB_USER_AGENT: &str = "heya-media/1.0 anidb-titles-sync";

#[derive(Clone, Debug)]
pub struct Key {
    pub id: i64,
    pub language: String,
}

impl Key {
    pub fn new(id: i64, language: &str) -> Option<Self> {
        let language = heya_metadata_api::locale(Some(language))?;
        (id > 0).then(|| Self {
            id,
            language: language.to_owned(),
        })
    }
}

pub async fn get(pool: &PgPool, key: &Key) -> Result<Option<(Snapshot, bool)>> {
    type Saved = (
        Option<Json<Movie>>,
        Option<Uuid>,
        i64,
        bool,
        Option<Uuid>,
        Option<Vec<u8>>,
    );
    let row: Option<Saved> = sqlx::query_as(
        "SELECT CASE WHEN movie_sha IS NULL THEN document END, entity_id,revision, state='ready' AND fresh_until>now(),archive_id,movie_sha
        FROM source_record WHERE external=$1::bigint::text AND language=$2 AND document IS NOT NULL
            AND provider='tmdb' AND kind='movie' AND NOT EXISTS(SELECT 1 FROM entity WHERE id=entity_id AND retired)",
    )
    .bind(key.id)
    .bind(&key.language)
    .fetch_optional(pool)
    .await?;
    let Some((local, owner, revision, fresh, id, sha)) = row else {
        return Ok(None);
    };
    if let Some(owner) = owner {
        crate::catalog::enrichment::on_read(pool, owner).await;
    }
    let movie = match id.zip(sha) {
        Some((id, sha)) => crate::archive::evidence::movie(id, sha).await?,
        None => local.context("missing movie response")?.0,
    };
    Ok(Some((
        Snapshot {
            language: key.language.clone(),
            revision,
            movie,
        },
        fresh,
    )))
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, sqlx::FromRow, PartialEq, Eq)]
pub struct SourceKey {
    pub provider: String,
    pub kind: String,
    pub external: String,
    pub language: String,
}

impl SourceKey {
    pub fn new(provider: &str, kind: &str, external: &str, language: &str) -> Self {
        Self {
            provider: provider.into(),
            kind: kind.into(),
            external: external.into(),
            language: language.into(),
        }
    }
    pub fn legacy(&self) -> bool {
        self.provider == "tmdb" && self.kind == "movie"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JobArgs)]
#[river(kind = "fetch_source")]
pub struct FetchSource {
    previous_attempts: i32,
    generation: Uuid,
}

pub async fn progress(pool: &PgPool, client: Uuid, request: Uuid) -> Result<Option<Progress>> {
    Ok(progress_batch(pool, client, &[request])
        .await?
        .remove(&request))
}

/// Resolve private receipts together. An unknown ID and a receipt issued to
/// another installation are both absent from the result.
pub async fn progress_batch(
    pool: &PgPool,
    client: Uuid,
    requests: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, Progress>> {
    #[derive(sqlx::FromRow)]
    struct Entry {
        id: Uuid,
        #[sqlx(flatten)]
        progress: Progress,
    }
    let rows = sqlx::query_as::<_, Entry>(
        "SELECT r.id, s.state, s.attempts, s.revision, s.error_code, s.entity_id
         FROM receipt r JOIN source_record s USING (generation)
         WHERE r.client_id=$1 AND r.id=ANY($2)",
    )
    .bind(client)
    .bind(requests)
    .fetch_all(pool)
    .await?;
    // A worker can settle a receipt just before delivering its publication.
    // Flush once for the whole page before advertising ready editions.
    if rows
        .iter()
        .any(|entry| entry.progress.state == "ready" && entry.progress.entity_id.is_some())
    {
        crate::archive::catalog::drain(pool).await?;
    }
    Ok(rows.into_iter().map(|row| (row.id, row.progress)).collect())
}

pub async fn explain(pool: &PgPool, key: &Key) -> sqlx::Result<Option<Progress>> {
    sqlx::query_as(
        "SELECT state, attempts, revision, error_code, entity_id FROM source_record
        WHERE provider='tmdb' AND kind='movie' AND external=$1::bigint::text AND language=$2",
    )
    .bind(key.id)
    .bind(&key.language)
    .fetch_optional(pool)
    .await
}

#[derive(Debug)]
pub enum Admission {
    Fresh,
    Pending(Receipt),
    Missing,
    Failed,
    Paused,
    Full,
    NotFailed,
}

#[derive(sqlx::FromRow)]
struct Current {
    generation: Uuid,
    state: String,
    fresh: bool,
    retired: bool,
    retryable: bool,
}

// All starts (including CLI retries) use one short admission transaction. The gate
// serializes cold misses and quotas across API replicas. No network I/O under it.
pub async fn ensure(
    pool: &PgPool,
    jobs: &Client,
    caller: Uuid,
    key: &Key,
    retry: bool,
) -> Result<Admission> {
    let source = SourceKey::new("tmdb", "movie", &key.id.to_string(), &key.language);
    admit(pool, jobs, caller, &source, None, retry, None).await
}

pub async fn admit(
    pool: &PgPool,
    jobs: &Client,
    caller: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
    input: Option<&crate::catalog::fingerprint::Input>,
) -> Result<Admission> {
    if !retry {
        let fresh: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM source_record
              WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4
              AND state='ready' AND fresh_until>now()
              AND NOT EXISTS(SELECT 1 FROM entity WHERE id=entity_id AND retired))",
        )
        .bind(&key.provider)
        .bind(&key.kind)
        .bind(&key.external)
        .bind(&key.language)
        .fetch_one(pool)
        .await?;
        if fresh {
            return Ok(Admission::Fresh);
        }
    }
    let mut tx = begin_postgres(pool).await?;
    let status = reserve(&mut tx, jobs, caller, key, owner, retry, input).await?;
    let Admission::Pending(Receipt {
        request_id: generation,
    }) = status
    else {
        // A lookup that was put off is recorded even though nothing is pending.
        tx.commit().await?;
        return Ok(status);
    };
    // CLI requests are inspected locally by key. Only API callers need a private receipt.
    let request_id = if caller.is_nil() {
        generation
    } else {
        // The generation is locked above. A join can reuse its receipt without writing.
        sqlx::query_scalar(
            "WITH created AS (
                INSERT INTO receipt(generation,client_id) VALUES($1,$2)
                ON CONFLICT DO NOTHING RETURNING id
             )
             SELECT id FROM created UNION ALL
             SELECT id FROM receipt WHERE generation=$1 AND client_id=$2",
        )
        .bind(generation)
        .bind(caller)
        .fetch_one(&mut *tx)
        .await?
    };
    tx.commit().await?;
    Ok(Admission::Pending(Receipt { request_id }))
}

/// A source for follow-up or operator work, within its own share of the queue.
pub(crate) async fn reserve(
    tx: &mut crate::catalog::Tx<'_>,
    jobs: &Client,
    caller: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
    input: Option<&crate::catalog::fingerprint::Input>,
) -> Result<Admission> {
    admission(tx, jobs, caller, key, owner, retry, input, false).await
}

/// A source that a lookup waits for.
pub(crate) async fn reserve_lookup(
    tx: &mut crate::catalog::Tx<'_>,
    jobs: &Client,
    caller: Uuid,
    key: &SourceKey,
    input: Option<&crate::catalog::fingerprint::Input>,
) -> Result<Admission> {
    admission(tx, jobs, caller, key, None, false, input, true).await
}

// Caller holds the transaction until it has attached either a legacy receipt
// or a durable lookup. A worker cannot publish in the gap between the two.
#[allow(clippy::too_many_arguments)]
async fn admission(
    tx: &mut crate::catalog::Tx<'_>,
    jobs: &Client,
    caller: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
    input: Option<&crate::catalog::fingerprint::Input>,
    lookup: bool,
) -> Result<Admission> {
    // Enforce a single outstanding budget across the provider queues.
    sqlx::query("SELECT pg_advisory_xact_lock(27090341)")
        .execute(&mut **tx)
        .await?;
    crate::catalog::suggestions::gate(tx, &key.provider).await?;
    // A ban locks the gate for update, so it still waits for this admission.
    // Claims and dispatch only move the next start and can go on.
    let (paused,banned,defer):(bool,bool,bool)=sqlx::query_as(
        "SELECT paused OR coalesce(blocked_until>clock_timestamp()+interval '15 minutes',false),
        coalesce(banned_until>clock_timestamp(),false),
        next_start>clock_timestamp()+interval '1500 milliseconds' FROM provider_gate WHERE provider=$1 FOR KEY SHARE")
            .bind(&key.provider)
            .fetch_one(&mut **tx)
            .await?;
    // Give a configured local mirror a chance during normal start spacing.
    // The worker still enforces the shared gate on every actual HTTP miss.
    // Strict text searches always wait in the deferred set, where dispatch
    // starts lookups by ID first.
    let defer = (defer || crate::catalog::store_search::strict(key))
        && !(key.provider == "musicbrainz" && crate::musicbrainz::read_enabled());
    let current: Option<Current> = sqlx::query_as(
        "SELECT generation, state, coalesce(fresh_until>now(),false) AS fresh,
                EXISTS(SELECT 1 FROM entity WHERE id=entity_id AND retired) AS retired,
                coalesce(error_code IN ('quota_exhausted','later') OR
                    (error_code='expired' AND attempts=0) OR
                    (starts_with(kind,'search_') AND deadline<now()) OR
                    (provider='acoustid' AND error_code IN ('provider_disabled','credentials_rejected')) OR
                    -- A failure that need not last, for a source that never
                    -- made a record.
                    (entity_id IS NULL AND deadline<now() AND error_code IN
                        ('budget_exhausted','upstream_unavailable','rate_limited')) OR
                    -- The parser may have changed since, or the provider.
                    (entity_id IS NULL AND error_code='invalid_response'
                        AND deadline<now()-interval '1 day') OR
                    -- A lookup by ID that never made a record, such as one for
                    -- a merged ID, can be asked again once its budget ran out.
                    (provider='musicbrainz' AND entity_id IS NULL
                        AND (error_code='expired'
                            OR error_code IN ('invalid_response','rate_limited') AND deadline<now())),
                    false) AS retryable
         FROM source_record WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4 FOR UPDATE",
    )
    .bind(&key.provider).bind(&key.kind).bind(&key.external).bind(&key.language)
    .fetch_optional(&mut **tx)
    .await?;
    if current.as_ref().is_some_and(|c| c.retired) {
        return Ok(Admission::Missing);
    }
    if retry && current.as_ref().is_none_or(|m| m.state != "failed") {
        return Ok(Admission::NotFailed);
    }
    let generation = match current {
        Some(m) if m.state == "ready" && m.fresh => {
            return Ok(Admission::Fresh);
        }
        Some(m) if m.state == "missing" && m.fresh => return Ok(Admission::Missing),
        // A lease can expire while the provider gate is closed. A new demand
        // may requeue unstarted work through the same quota and spacing checks.
        // A fingerprint that failed for want of a working key is not an answer
        // either. A refused key also pauses the gate until the operator resumes.
        Some(m) if m.state == "failed" && !retry && !m.retryable => return Ok(Admission::Failed),
        Some(m) if matches!(m.state.as_str(), "queued" | "running") => m.generation,
        // A banned provider takes no new work. Record that it is to be asked
        // later, so that a lookup finishes with what the others know.
        _ if banned => {
            let recorded = sqlx::query(
                "INSERT INTO source_record AS s(provider,kind,external,language,generation,requested_by,state,deadline,entity_id,error_code)
                 VALUES($1,$2,$3,$4,$5,$6,'failed',now(),$7,'later')
                 ON CONFLICT(provider,kind,external,language) DO UPDATE SET state='failed',
                   error_code='later',lease_until=NULL,entity_id=coalesce(s.entity_id,excluded.entity_id)
                 WHERE s.document IS NULL")
                .bind(&key.provider).bind(&key.kind).bind(&key.external).bind(&key.language)
                .bind(Uuid::new_v4()).bind(caller).bind(owner)
                .execute(&mut **tx).await?;
            return Ok(if recorded.rows_affected() == 1 {
                Admission::Failed
            } else {
                Admission::Paused
            });
        }
        _ => {
            if paused {
                return Ok(Admission::Paused);
            }
            // Recheck headroom after locking the gate. Count unstarted work
            // against remaining credits, but only charge actual HTTP starts.
            // Leave a minute of the 15-minute lease for the final request.
            let (all, waiting, follow_ups): (i64, i64, i64) =
                sqlx::query_as(crate::limits::OUTSTANDING)
                    .bind(caller)
                    .fetch_one(&mut **tx)
                    .await?;
            let full = all >= crate::limits::ALL_QUEUE
                || if lookup {
                    waiting >= crate::limits::CLIENT_QUEUE
                } else {
                    follow_ups >= crate::limits::CLIENT_FOLLOW_UPS
                };
            let saturated: bool = sqlx::query_scalar(
                "WITH pending AS (
                    SELECT count(*) FILTER (WHERE state='queued') AS ahead,
                           count(*) FILTER (WHERE state='queued'
                               AND (provider<>'youtube' OR continuation IS NULL)) AS credits
                    FROM source_record WHERE state IN ('queued','running') AND provider=$1
                 ) SELECT coalesce(p.credits>=b.remaining,false) OR
                     (NOT $2 AND greatest(now(),g.next_start)+p.ahead*g.interval_ms*interval '1 millisecond'
                         >= now()+interval '14 minutes')
                 FROM pending p JOIN provider_gate g ON g.provider=$1
                 LEFT JOIN provider_usage b ON b.provider=g.provider",
            )
            .bind(&key.provider)
            .bind(key.provider == "musicbrainz" && crate::musicbrainz::read_enabled())
            .fetch_one(&mut **tx)
            .await?;
            if saturated {
                return Ok(Admission::Paused);
            }
            if full {
                return Ok(Admission::Full);
            }
            let generation = Uuid::new_v4();
            sqlx::query(
                "DELETE FROM candidate WHERE generation=(SELECT generation FROM source_record
                WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4)",
            )
            .bind(&key.provider)
            .bind(&key.kind)
            .bind(&key.external)
            .bind(&key.language)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "DELETE FROM receipt WHERE generation =
                (SELECT generation FROM source_record WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4)",
            )
            .bind(&key.provider).bind(&key.kind).bind(&key.external).bind(&key.language)
            .execute(&mut **tx).await?;
            sqlx::query(
                "INSERT INTO source_record(provider,kind,external,language,generation,requested_by,state,deadline,entity_id,deferred)
                 VALUES($1,$2,$3,$4,$5,$6,'queued',now()+interval '15 minutes',$7,$8)
                 ON CONFLICT(provider,kind,external,language) DO UPDATE SET generation=$5,requested_by=$6,
                   state='queued',deferred=excluded.deferred,continuation=NULL,attempts=0,error_code=NULL,lease_until=NULL,deadline=excluded.deadline")
                .bind(&key.provider).bind(&key.kind).bind(&key.external).bind(&key.language)
                .bind(generation).bind(caller).bind(owner).bind(defer).execute(&mut **tx).await?;
            if let Some(input) = input {
                sqlx::query(
                    "INSERT INTO fingerprint_input(generation,duration,fingerprint,expires)
                    VALUES($1,$2,$3,now()+interval '15 minutes')",
                )
                .bind(generation)
                .bind(input.duration)
                .bind(&input.fingerprint)
                .execute(&mut **tx)
                .await?;
            }
            if !defer {
                jobs.insert(FetchSource {
                    generation,
                    previous_attempts: 0,
                })
                .opts(InsertOpts::default().with_max_attempts(1))
                .tx(tx)
                .await?;
            }
            generation
        }
    };
    Ok(Admission::Pending(Receipt {
        request_id: generation,
    }))
}
