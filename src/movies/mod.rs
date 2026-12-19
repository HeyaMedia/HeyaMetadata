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
pub use worker::{dispatch, fetch, park_abandoned};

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
    let progress: Option<Progress> = sqlx::query_as(
        "SELECT state, attempts, revision, error_code, entity_id FROM source_record
        JOIN receipt USING (generation) WHERE client_id=$1 AND id=$2",
    )
    .bind(client)
    .bind(request)
    .fetch_optional(pool)
    .await?;
    // The receipt can become visible just before the worker delivers its
    // publication token. Readers expect an immediate detail lookup to work.
    if progress
        .as_ref()
        .is_some_and(|p| p.state == "ready" && p.entity_id.is_some())
    {
        crate::archive::catalog::drain(pool).await?;
    }
    Ok(progress)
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
    exhausted: bool,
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

// Caller holds the transaction until it has attached either a legacy receipt
// or a durable lookup. A worker cannot publish in the gap between the two.
pub(crate) async fn reserve(
    tx: &mut crate::catalog::Tx<'_>,
    jobs: &Client,
    caller: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
    input: Option<&crate::catalog::fingerprint::Input>,
) -> Result<Admission> {
    // Enforce a single outstanding budget across the provider queues.
    sqlx::query("SELECT pg_advisory_xact_lock(27090341)")
        .execute(&mut **tx)
        .await?;
    crate::catalog::suggestions::gate(tx, &key.provider).await?;
    let (paused,defer):(bool,bool)=sqlx::query_as(
        "SELECT paused OR coalesce(blocked_until>clock_timestamp()+interval '15 minutes',false),
        next_start>clock_timestamp()+interval '1500 milliseconds' FROM provider_gate WHERE provider=$1 FOR UPDATE")
            .bind(&key.provider)
            .fetch_one(&mut **tx)
            .await?;
    // Give a configured local mirror a chance during normal start spacing.
    // The worker still enforces the shared gate on every actual HTTP miss.
    let defer = defer && !(key.provider == "musicbrainz" && crate::musicbrainz::read_enabled());
    let current: Option<Current> = sqlx::query_as(
        "SELECT generation, state, coalesce(fresh_until>now(),false) AS fresh,
                EXISTS(SELECT 1 FROM entity WHERE id=entity_id AND retired) AS retired,
                coalesce(error_code='quota_exhausted',false) AS exhausted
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
        Some(m) if m.state == "failed" && !retry && !m.exhausted => return Ok(Admission::Failed),
        Some(m) if matches!(m.state.as_str(), "queued" | "running") => m.generation,
        _ => {
            if paused || super::budget::exhausted(tx, &key.provider).await? {
                return Ok(Admission::Paused);
            }
            let full: bool = sqlx::query_scalar(
                "SELECT count(*)>=500 OR count(*) FILTER (WHERE requested_by=$1)>=100
                 FROM source_record WHERE state IN ('queued','running')",
            )
            .bind(caller)
            .fetch_one(&mut **tx)
            .await?;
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
