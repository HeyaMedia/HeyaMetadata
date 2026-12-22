//! PostgreSQL publishes a source pointer only after ClickHouse returns
//! the original bytes. Hybrid mode also supports deferred transfers.
mod current;
pub(crate) use current::{biography, import, movie, publish, translations};

use super::{ClickHouse, catalog_enabled};
use crate::catalog::anime::titles;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool};
use std::{collections::BTreeMap, time::Duration};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};
use uuid::Uuid;

const RELATIONS: &str = "CREATE VIEW IF NOT EXISTS heya_relationships AS
 SELECT id AS observation,entity_id,provider,kind,external,language,revision,observed,
        edge.1 AS relation,edge.2 AS scheme,edge.3 AS target_kind,edge.4 AS target
 FROM heya_evidence FINAL ARRAY JOIN edges AS edge";

pub(super) async fn init(db: &ClickHouse) -> Result<()> {
    db.execute(include_str!("evidence.sql"), vec![]).await?;
    db.execute(RELATIONS, vec![]).await?;
    if catalog_enabled() {
        db.execute(
            "CREATE TABLE IF NOT EXISTS heya_movie (id UUID,body String CODEC(ZSTD(5)))
             ENGINE=ReplacingMergeTree ORDER BY id",
            vec![],
        )
        .await?;
        titles::init(db).await?;
    }
    db.execute(
        "CREATE VIEW IF NOT EXISTS heya_provider_metrics AS
        SELECT provider,kind,count() AS observations,uniqExact(entity_id) AS entities,
        sum(length(body)) AS json_bytes,max(observed) AS last_observed
        FROM heya_evidence FINAL GROUP BY provider,kind",
        vec![],
    )
    .await
}

pub async fn enabled<'a>(pool: impl sqlx::PgExecutor<'a>) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT hybrid FROM service_identity")
        .fetch_one(pool)
        .await?)
}

// Keep the same session lock from verification through the mode change.
// A session holding an advisory lock must never return to the pool.
async fn locked(pool: &PgPool) -> Result<PgConnection> {
    let mut conn = pool.acquire().await?.detach();
    ensure!(
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(18293431,4)")
            .fetch_one(&mut conn)
            .await?,
        "another evidence transfer is running"
    );
    Ok(conn)
}

async fn configure(conn: &mut PgConnection, enable: bool) -> Result<()> {
    let mut tx = conn.begin().await?;
    let storage = if enable && catalog_enabled() {
        "clickhouse"
    } else {
        "postgres"
    };
    sqlx::query("UPDATE service_identity SET hybrid=$1, catalog_storage=$2")
        .bind(enable)
        .bind(storage)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE task_schedule SET next_run=CASE WHEN $1 THEN coalesce(next_run,now()) END
         WHERE name='clickhouse_flush'",
    )
    .bind(enable)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn enable(pool: &PgPool, db: &ClickHouse) -> Result<()> {
    let mut conn = locked(pool).await?;
    let unchanged: bool =
        sqlx::query_scalar("SELECT hybrid AND catalog_storage=$1 FROM service_identity")
            .bind(if catalog_enabled() {
                "clickhouse"
            } else {
                "postgres"
            })
            .fetch_one(&mut conn)
            .await?;
    if unchanged {
        // A restart should still catch a missing or misdirected archive.
        // Check a single pointer, leaving a complete audit to archive verify.
        let sample: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT archive_id,archive_sha FROM source_record
             WHERE archive_id IS NOT NULL ORDER BY archive_id LIMIT 1",
        )
        .fetch_optional(&mut conn)
        .await?;
        if let Some(pointer) = sample {
            read(db, &[pointer]).await?;
        }
        return Ok(());
    }
    scan(&mut conn, db, false).await?;
    configure(&mut conn, true).await
}

// The caller supplies only typed UUIDs from PostgreSQL. Verify the raw
// serialization before decoding and refuse partially restored evidence.
async fn read(db: &ClickHouse, refs: &[(Uuid, Vec<u8>)]) -> Result<BTreeMap<Uuid, String>> {
    read_table(db, refs, "heya_evidence").await
}

async fn read_table(
    db: &ClickHouse,
    refs: &[(Uuid, Vec<u8>)],
    table: &'static str,
) -> Result<BTreeMap<Uuid, String>> {
    let mut result = BTreeMap::new();
    for chunk in refs.chunks(64) {
        let ids = chunk
            .iter()
            .map(|(id, _)| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        // Without FINAL, which is slow here. A document that was sent twice
        // comes back twice, and the checksum says which text is the one.
        let sql = format!("SELECT id,body FROM {table} WHERE id IN ({ids}) FORMAT JSONEachRow");
        let data = db.query(&sql, &[], vec![]).await?;
        for line in data.lines() {
            #[derive(serde::Deserialize)]
            struct Row {
                id: Uuid,
                body: String,
            }
            let row: Row = serde_json::from_str(line)?;
            let hash = Sha256::digest(row.body.as_bytes());
            if chunk
                .iter()
                .any(|(id, sha)| *id == row.id && hash.as_slice() == sha.as_slice())
                || !result.contains_key(&row.id)
            {
                result.insert(row.id, row.body);
            }
        }
        for (id, hash) in chunk {
            let text = result
                .get(id)
                .context("incomplete ClickHouse evidence, restore the matching archive")?;
            ensure!(
                Sha256::digest(text.as_bytes()).as_slice() == hash.as_slice(),
                "observation checksum mismatch"
            );
        }
    }
    Ok(result)
}

// Rebuilds decode typed facts. The evidence CLI needs the original fields,
// including any that the current catalog model does not recognize.
pub async fn documents<T: serde::de::DeserializeOwned>(
    refs: &[(Uuid, Vec<u8>)],
) -> Result<BTreeMap<Uuid, T>> {
    decode(refs, "heya_evidence").await
}

async fn decode<T: serde::de::DeserializeOwned>(
    refs: &[(Uuid, Vec<u8>)],
    table: &'static str,
) -> Result<BTreeMap<Uuid, T>> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (mut docs, missing) = kept(table, refs);
    if !missing.is_empty() {
        let db = ClickHouse::connect()?;
        let read = tokio::time::timeout(Duration::from_secs(3), read_table(&db, &missing, table))
            .await
            .context("timed out retrieving source evidence")??;
        for (id, hash) in &missing {
            if let Some(text) = read.get(id) {
                let text: Arc<str> = text.as_str().into();
                keep(table, *id, hash.clone(), text.clone());
                docs.insert(*id, text);
            }
        }
    }
    docs.into_iter()
        .map(|(id, s)| Ok((id, serde_json::from_str(&s)?)))
        .collect()
}

/// Evidence read or written lately. A document never changes and its checksum
/// names it, so a record that is rebuilt again need not fetch it again.
#[derive(Default)]
struct Kept {
    now: HashMap<Name, Arc<str>>,
    before: HashMap<Name, Arc<str>>,
    bytes: usize,
}

type Name = (&'static str, Uuid, Vec<u8>);

/// What one of the two halves holds before the older one is dropped.
const KEPT_BYTES: usize = 48 * 1024 * 1024;

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);

/// The documents that are at hand, and the ones that still have to be read.
fn kept(
    table: &'static str,
    refs: &[(Uuid, Vec<u8>)],
) -> (BTreeMap<Uuid, Arc<str>>, Vec<(Uuid, Vec<u8>)>) {
    let cache = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut found = BTreeMap::new();
    let mut missing = Vec::new();
    for (id, hash) in refs {
        let name = (table, *id, hash.clone());
        match cache.now.get(&name).or_else(|| cache.before.get(&name)) {
            Some(text) => {
                found.insert(*id, text.clone());
            }
            None => missing.push((*id, hash.clone())),
        }
    }
    (found, missing)
}

/// The text has to be the one its checksum was verified against.
fn keep(table: &'static str, id: Uuid, hash: Vec<u8>, text: Arc<str>) {
    let mut cache = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.bytes + text.len() > KEPT_BYTES {
        cache.before = std::mem::take(&mut cache.now);
        cache.bytes = 0;
    }
    cache.bytes += text.len();
    cache.now.insert((table, id, hash), text);
}

pub(super) async fn latest(pool: &PgPool, provider: &str, entity: Uuid) -> Result<String> {
    let (id,hash):(Uuid, Vec<u8>)=sqlx::query_as(
        "SELECT archive_id,archive_sha FROM (
           SELECT archive_id,archive_sha,checked_at FROM source_record
             WHERE entity_id=$1 AND provider=$2
           UNION ALL SELECT archive_id,archive_sha,imported_at FROM imported_source
             WHERE entity_id=$1 AND provider=$2
         ) current WHERE archive_id IS NOT NULL ORDER BY checked_at DESC NULLS LAST,archive_id LIMIT 1")
        .bind(entity).bind(provider).fetch_optional(pool).await?.context("no archived response")?;
    read(&ClickHouse::connect()?, &[(id, hash)])
        .await?
        .remove(&id)
        .context("missing evidence")
}

#[derive(sqlx::FromRow)]
struct Local {
    generation: Uuid,
    entity_id: Uuid,
    revision: i64,
    body: String,
    line: String,
}

async fn send(conn: &mut PgConnection, db: &ClickHouse) -> Result<i64> {
    // Limit bytes before materializing the encoded JSONEachRow strings.
    let rows:Vec<Local>=sqlx::query_as(
        "WITH candidates AS MATERIALIZED (
           SELECT generation,checked_at,octet_length(coalesce(facts,document)::text) AS bytes
             FROM source_record WHERE state='ready' AND entity_id IS NOT NULL AND digest IS NOT NULL AND archive_id IS NULL
             ORDER BY checked_at,generation LIMIT 100
         ), batch AS (
           SELECT generation,sum(bytes) OVER(ORDER BY checked_at,generation) AS total,
             row_number() OVER(ORDER BY checked_at,generation) AS pos FROM candidates)
         SELECT s.generation,s.entity_id,s.revision,coalesce(s.facts,s.document)::text AS body,
            json_build_object('id',s.generation,'entity_id',s.entity_id,'revision',s.revision,
             'observed',(extract(epoch FROM s.checked_at)*1000000)::bigint,'kind',s.kind,
             'provider',s.provider,'external',s.external,'language',s.language,
             'body',coalesce(s.facts,s.document)::text)::text AS line
            FROM source_record s JOIN batch b USING(generation) WHERE b.pos=1 OR b.total<=16777216")
        .fetch_all(&mut *conn).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut data = Vec::new();
    let mut refs = Vec::new();
    for row in &rows {
        refs.push((row.generation, Sha256::digest(row.body.as_bytes()).to_vec()));
        data.extend_from_slice(row.line.as_bytes());
        data.push(b'\n');
    }
    db.execute("INSERT INTO heya_evidence (id,entity_id,provider,kind,external,language,revision,observed,body) FORMAT JSONEachRow",data).await?;
    let documents = read(db, &refs).await?;
    // The local summary keeps legacy movie payloads and only the fields
    // consumed by SQL for translation, freshness, watch and lyric matching.
    let mut count = 0;
    for (row, (id, hash)) in rows.into_iter().zip(refs) {
        ensure!(
            documents.get(&id) == Some(&row.body),
            "ClickHouse round-trip mismatch"
        );
        count+=sqlx::query("UPDATE source_record s SET archive_id=$1,archive_sha=$2,
            document=CASE WHEN facts IS NULL THEN source_summary(document,provider,kind) ELSE document END,
            facts=CASE WHEN facts IS NOT NULL THEN source_summary(facts,provider,kind) END
            WHERE generation=$1 AND revision=$3 AND entity_id=$4 AND archive_id IS NULL
              AND state='ready' AND sha256(convert_to(coalesce(facts,document)::text,'UTF8'))=$2")
            .bind(id).bind(hash).bind(row.revision).bind(row.entity_id).execute(&mut *conn).await?.rows_affected() as i64;
    }
    Ok(count)
}

pub(super) async fn transfer(pool: &PgPool, limit: i64) -> Result<i64> {
    if catalog_enabled() {
        // Publication already verified and stored the observation.
        return Ok(0);
    }
    let mut conn = locked(pool).await?;
    if !enabled(&mut conn).await? {
        return Ok(0);
    }
    let db = ClickHouse::connect()?;
    let mut count = 0;
    for _ in 0..limit {
        let n = send(&mut conn, &db).await?;
        if n == 0 {
            break;
        }
        count += n;
    }
    Ok(count)
}

pub(super) async fn verify(pool: &PgPool, restore: bool) -> Result<i64> {
    let db = ClickHouse::connect()?;
    let mut conn = locked(pool).await?;
    if restore {
        ensure!(
            !catalog_enabled(),
            "only hybrid storage supports archive restore"
        );
        // Keep delivery paused even if a later read fails. A retry resumes
        // from the remaining pointers without re-archiving restored rows.
        configure(&mut conn, false).await?;
    }
    scan(&mut conn, &db, restore).await
}

async fn scan(conn: &mut PgConnection, db: &ClickHouse, restore: bool) -> Result<i64> {
    if catalog_enabled() {
        titles::verify(conn, db).await?;
    }
    let mut after = None::<Uuid>;
    let mut count = 0;
    loop {
        type Pointer = (Uuid, Vec<u8>, Option<Vec<u8>>);
        let pointers: Vec<Pointer> = sqlx::query_as(
            "SELECT archive_id,archive_sha,movie_sha FROM source_record
             WHERE archive_id IS NOT NULL AND ($1::uuid IS NULL OR archive_id>$1)
             UNION ALL
             SELECT archive_id,archive_sha,NULL::bytea FROM imported_source
             WHERE $2 AND archive_id IS NOT NULL AND ($1::uuid IS NULL OR archive_id>$1)
             ORDER BY archive_id LIMIT 32",
        )
        .bind(after)
        .bind(catalog_enabled())
        .fetch_all(&mut *conn)
        .await?;
        let Some(last) = pointers.last() else {
            return Ok(count);
        };
        after = Some(last.0);
        let movies: Vec<_> = pointers
            .iter()
            .filter_map(|(id, _, hash)| hash.clone().map(|sha| (*id, sha)))
            .collect();
        read_table(db, &movies, "heya_movie").await?;
        let refs: Vec<_> = pointers
            .into_iter()
            .map(|(id, hash, _)| (id, hash))
            .collect();
        let docs = read(db, &refs).await?;
        if !restore {
            count += refs.len() as i64;
            continue;
        }
        for (id, hash) in refs {
            // Restore the verified PostgreSQL text directly. A JSON round
            // trip through f64 would lose precision on numeric fields.
            let body = docs.get(&id).context("missing evidence")?;
            let result = sqlx::query(
                "UPDATE source_record SET
                 document=CASE WHEN facts IS NULL THEN $2::text::jsonb ELSE document END,
                 facts=CASE WHEN facts IS NOT NULL THEN $2::text::jsonb END,
                 archive_id=NULL,archive_sha=NULL
                 WHERE archive_id=$1 AND archive_sha=$3",
            )
            .bind(id)
            .bind(body)
            .bind(hash)
            .execute(&mut *conn)
            .await?;
            count += result.rows_affected() as i64;
        }
    }
}
