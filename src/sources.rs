//! What is asked of providers: one row for each part of one thing at one
//! provider, with the newest answer beside it. The rows are also the queue.

use std::{
    collections::HashSet,
    io::{Read, Write},
    sync::{LazyLock, RwLock},
};

use anyhow::Result;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, Postgres, Transaction};

/// The address of a source. `kind` is the section and `external` the ID or the
/// search text, under the names that the provider adapters use.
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
    /// TMDB movies also have their own API with the provider's shape.
    pub fn legacy(&self) -> bool {
        self.provider == "tmdb" && self.kind == "movie"
    }
}

// How long an answer serves before a new demand asks again.
macro_rules! fresh {
    () => {
        "coalesce(s.checked_at > now() - CASE
            WHEN s.section='isrc' THEN interval '30 days'
            WHEN s.state='missing' THEN interval '1 day'
            WHEN starts_with(s.section,'search_') THEN
                interval '7 days'
            WHEN s.section='track_video' THEN interval '14 days'
            WHEN s.section='album_preview' THEN interval '5 minutes'
            ELSE interval '24 hours' END, false)"
    };
}

// A settled source that a demand puts back in the queue. AniDB bans those who
// ask for one anime twice a day.
macro_rules! stale {
    () => {
        concat!(
            "(s.state IN ('ready','missing') AND NOT ",
            fresh!(),
            " OR s.state='failed' AND coalesce(s.checked_at < now() - CASE
                WHEN s.provider='anidb' THEN interval '24 hours'
                WHEN s.error='invalid_response' THEN interval '1 day'
                WHEN s.error IN ('provider_disabled','credentials_rejected') THEN interval '1 hour'
                ELSE interval '15 minutes' END, true))"
        )
    };
}

/// An answer that was read once counts until a new one takes its place: a
/// refresh that waits, runs or fails takes nothing away. Only a provider that
/// says the record is not there does. `changed_at` says that there was one, as
/// it is set when an answer is read and cleared by "missing".
macro_rules! has_answer {
    ($source:literal) => {
        concat!(
            "(",
            $source,
            ".state<>'missing' AND (",
            $source,
            ".state='ready' OR ",
            $source,
            ".changed_at IS NOT NULL))"
        )
    };
}
pub(crate) use has_answer;

// Such a source while it is asked again, or after that failed.
macro_rules! kept {
    () => {
        "(s.changed_at IS NOT NULL AND s.state IN ('waiting','running','failed'))"
    };
}

/// The state of a source as a demand sees it. One whose earlier answer still
/// counts reads as ready and fresh.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Status {
    pub id: i32,
    pub item_id: Option<i32>,
    pub state: String,
    pub error: Option<String>,
    pub fresh: bool,
    pub stale: bool,
    /// The refresh failed long enough ago: a demand queues it again and still
    /// reads the earlier answer.
    pub again: bool,
}

/// The stored language of a source. Untagged sources have none.
pub(crate) async fn language(conn: &mut PgConnection, code: &str) -> Result<Option<i16>> {
    Ok(match code {
        "" | "und" => None,
        code => Some(crate::terms::id(conn, "language", code, code).await?),
    })
}

pub(crate) async fn status(conn: &mut PgConnection, key: &SourceKey) -> Result<Option<Status>> {
    let language = language(conn, &key.language).await?;
    Ok(sqlx::query_as(AssertSqlSafe(concat!(
        "SELECT s.id,s.item_id,CASE WHEN ",
        kept!(),
        " THEN 'ready' ELSE s.state END AS state,s.error,",
        kept!(),
        " OR ",
        fresh!(),
        " AS fresh,",
        stale!(),
        " AS stale,",
        kept!(),
        " AND ",
        stale!(),
        " AS again FROM sources s
         WHERE s.provider=$1 AND s.section=$2 AND s.key=$3 AND s.language_id IS NOT DISTINCT FROM $4"
    )))
    .bind(&key.provider)
    .bind(&key.kind)
    .bind(&key.external)
    .bind(language)
    .fetch_optional(conn)
    .await?)
}

/// The source for this address, queued when it has no answer that still
/// serves. Returns its ID.
pub(crate) async fn request(
    tx: &mut Transaction<'_, Postgres>,
    item_id: Option<i32>,
    provider: &str,
    section: &str,
    key: &str,
    language: &str,
) -> Result<i32> {
    let address = SourceKey::new(provider, section, key, language);
    if let Some(found) = status(tx, &address).await?
        && !found.stale
        && (item_id.is_none() || found.item_id.is_some())
    {
        return Ok(found.id);
    }
    let language = self::language(tx, language).await?;
    known_provider(tx, provider).await?;
    Ok(sqlx::query_scalar(AssertSqlSafe(concat!(
        "INSERT INTO sources AS s(item_id,provider,section,key,language_id,state,retry_at)
         VALUES($1,$2,$3,$4,$5,'waiting',now())
         ON CONFLICT(provider,section,key,language_id) DO UPDATE SET
           item_id=coalesce(s.item_id,excluded.item_id),
           state=CASE WHEN ",
        stale!(),
        " THEN 'waiting' ELSE s.state END,
           attempts=CASE WHEN ",
        stale!(),
        " THEN 0 ELSE s.attempts END,
           retry_at=CASE WHEN ",
        stale!(),
        " THEN now() ELSE s.retry_at END,
           -- Lyrics keep no answer to mark them by.
           changed_at=CASE WHEN s.state='ready' THEN coalesce(s.changed_at,s.checked_at)
               ELSE s.changed_at END
         RETURNING id"
    )))
    .bind(item_id)
    .bind(provider)
    .bind(section)
    .bind(key)
    .bind(language)
    .fetch_one(&mut **tx)
    .await?)
}

/// Providers whose row is committed.
static PROVIDERS: LazyLock<RwLock<HashSet<String>>> = LazyLock::new(Default::default);

/// A provider that the schema does not list gets the careful default.
async fn known_provider(conn: &mut PgConnection, provider: &str) -> Result<()> {
    if PROVIDERS.read().expect("providers").contains(provider) {
        return Ok(());
    }
    let committed: Option<bool> = sqlx::query_scalar(
        "SELECT coalesce(xmin::text::bigint<>pg_current_xact_id_if_assigned()::text::bigint
           % 4294967296,true) FROM providers WHERE provider=$1",
    )
    .bind(provider)
    .fetch_optional(&mut *conn)
    .await?;
    match committed {
        Some(true) => {
            PROVIDERS
                .write()
                .expect("providers")
                .insert(provider.to_owned());
        }
        // Added by this transaction, which can still be rolled back.
        Some(false) => {}
        None => {
            sqlx::query(
                "INSERT INTO providers(provider,interval_ms,slots) VALUES($1,1100,1)
                 ON CONFLICT DO NOTHING",
            )
            .bind(provider)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

/// The addresses that have no source yet, at providers that a worker asks, by
/// their place in `keys`. One statement for all of them.
pub(crate) async fn unasked(conn: &mut PgConnection, keys: &[&SourceKey]) -> Result<Vec<usize>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut languages = Vec::with_capacity(keys.len());
    for key in keys {
        languages.push(language(conn, &key.language).await?);
    }
    let found: Vec<i64> = sqlx::query_scalar(
        "SELECT w.n FROM unnest($1::text[],$2::text[],$3::text[],$4::smallint[])
           WITH ORDINALITY w(provider,section,key,language_id,n)
         WHERE NOT EXISTS(SELECT FROM sources s
             WHERE s.provider=w.provider AND s.section=w.section AND s.key=w.key
               AND s.language_id IS NOT DISTINCT FROM w.language_id)
           AND coalesce((SELECT NOT paused AND blocked_until IS DISTINCT FROM 'infinity'
               FROM providers p WHERE p.provider=w.provider),true)
         ORDER BY w.n",
    )
    .bind(keys.iter().map(|k| k.provider.as_str()).collect::<Vec<_>>())
    .bind(keys.iter().map(|k| k.kind.as_str()).collect::<Vec<_>>())
    .bind(keys.iter().map(|k| k.external.as_str()).collect::<Vec<_>>())
    .bind(languages)
    .fetch_all(conn)
    .await?;
    Ok(found.into_iter().map(|n| n as usize - 1).collect())
}

/// Queue addresses that `unasked` found, with one insert. One that another
/// transaction added meanwhile keeps its state.
pub(crate) async fn queue(
    tx: &mut Transaction<'_, Postgres>,
    item_id: i32,
    keys: &[&SourceKey],
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut languages = Vec::with_capacity(keys.len());
    for key in keys {
        known_provider(tx, &key.provider).await?;
        languages.push(language(tx, &key.language).await?);
    }
    sqlx::query(
        "INSERT INTO sources AS s(item_id,provider,section,key,language_id,state,retry_at)
         SELECT DISTINCT $1,w.provider,w.section,w.key,w.language_id,'waiting',now()
         FROM unnest($2::text[],$3::text[],$4::text[],$5::smallint[])
           w(provider,section,key,language_id)
         -- The same order for everyone, so that two writers cannot wait in a circle.
         ORDER BY 2,3,4,5
         ON CONFLICT(provider,section,key,language_id) DO UPDATE SET
           item_id=coalesce(s.item_id,excluded.item_id)",
    )
    .bind(item_id)
    .bind(keys.iter().map(|k| k.provider.as_str()).collect::<Vec<_>>())
    .bind(keys.iter().map(|k| k.kind.as_str()).collect::<Vec<_>>())
    .bind(keys.iter().map(|k| k.external.as_str()).collect::<Vec<_>>())
    .bind(languages)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Put a waiting source before all background work, because somebody waits.
pub(crate) async fn urgent(conn: &mut PgConnection, id: i32) -> Result<()> {
    sqlx::query(
        "UPDATE sources SET retry_at='-infinity'
         WHERE id=$1 AND state='waiting' AND attempts=0 AND retry_at<=now()
           AND retry_at>'-infinity'",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) fn pack(body: &[u8]) -> Result<Vec<u8>> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(body)?;
    Ok(gzip.finish()?)
}

pub(crate) fn unpack(body: &[u8]) -> Result<Vec<u8>> {
    let mut plain = Vec::new();
    GzDecoder::new(body).read_to_end(&mut plain)?;
    Ok(plain)
}

/// Keep an answer. False when it equals the kept one, so nothing was written.
pub(crate) async fn answer(
    tx: &mut Transaction<'_, Postgres>,
    source_id: i32,
    body: &[u8],
) -> Result<bool> {
    let checksum = Sha256::digest(body).to_vec();
    let same: Option<bool> =
        sqlx::query_scalar("SELECT checksum=$2 FROM answers WHERE source_id=$1")
            .bind(source_id)
            .bind(&checksum)
            .fetch_optional(&mut **tx)
            .await?;
    if same == Some(true) {
        return Ok(false);
    }
    sqlx::query(
        "WITH kept AS (
            INSERT INTO answers(source_id,checksum,body) VALUES($1,$2,$3)
            ON CONFLICT(source_id) DO UPDATE
              SET received_at=now(),checksum=excluded.checksum,body=excluded.body
         )
         UPDATE sources SET changed_at=now() WHERE id=$1",
    )
    .bind(source_id)
    .bind(checksum)
    .bind(pack(body)?)
    .execute(&mut **tx)
    .await?;
    crate::catalog::pages::note(tx, source_id, body).await?;
    Ok(true)
}

/// The kept answer of a source.
pub(crate) async fn body(conn: &mut PgConnection, source_id: i32) -> Result<Option<Vec<u8>>> {
    let body: Option<Vec<u8>> = sqlx::query_scalar("SELECT body FROM answers WHERE source_id=$1")
        .bind(source_id)
        .fetch_optional(conn)
        .await?;
    body.map(|body| unpack(&body)).transpose()
}

pub(crate) enum Finish<'a> {
    Ready,
    Missing,
    Failed(&'a str),
    /// Ask again after this many seconds.
    Retry(&'a str, u64),
    /// The provider pauses for everyone. That is no attempt.
    Refused(&'a str),
}

/// Record how a request for a source ended.
pub(crate) async fn finish(
    tx: &mut Transaction<'_, Postgres>,
    source_id: i32,
    outcome: Finish<'_>,
) -> Result<()> {
    let refused = matches!(outcome, Finish::Refused(..));
    let (state, error, delay) = match outcome {
        Finish::Ready => ("ready", None, None),
        Finish::Missing => ("missing", Some("not_found"), None),
        Finish::Failed(code) => ("failed", Some(code), None),
        Finish::Retry(code, secs) => ("waiting", Some(code), Some(secs as f64)),
        Finish::Refused(code) => ("waiting", Some(code), None),
    };
    sqlx::query(
        "WITH done AS (UPDATE sources SET state=$2,error=$3,lease_until=NULL,
           -- The provider itself pauses, so a refused source keeps its place.
           retry_at=CASE WHEN $5 THEN '-infinity' ELSE now()+make_interval(secs=>$4) END,
           checked_at=CASE WHEN $2='waiting' THEN checked_at ELSE now() END,
           changed_at=CASE $2 WHEN 'ready' THEN coalesce(changed_at,now())
               WHEN 'missing' THEN NULL ELSE changed_at END,
           attempts=CASE WHEN $2 IN ('ready','missing') THEN 0
               WHEN $5 THEN greatest(attempts-1,0) ELSE attempts END
         WHERE id=$1 RETURNING provider,state,checked_at)
         INSERT INTO provider_activity AS a(provider,matches,misses,failures,last_success)
          SELECT provider,(state='ready')::int,(state='missing')::int,(state='failed')::int,
                 CASE WHEN state='ready' THEN checked_at END
          FROM done WHERE state IN ('ready','missing','failed')
         ON CONFLICT(provider,day) DO UPDATE SET matches=a.matches+excluded.matches,
           misses=a.misses+excluded.misses, failures=a.failures+excluded.failures,
           last_success=greatest(a.last_success,excluded.last_success)",
    )
    .bind(source_id)
    .bind(state)
    .bind(error)
    .bind(delay)
    .bind(refused)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// False for a provider that is paused or that no worker is set up to ask.
pub(crate) async fn enabled(conn: &mut PgConnection, provider: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT NOT paused AND blocked_until IS DISTINCT FROM 'infinity'
                          FROM providers WHERE provider=$1),true)",
    )
    .bind(provider)
    .fetch_one(conn)
    .await
}
