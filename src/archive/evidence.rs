//! The latest observation belongs to PostgreSQL until a ClickHouse copy
//! round-trips. The final compare-and-swap is also the visibility boundary.
use super::ClickHouse;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

const RELATIONS: &str = "CREATE VIEW IF NOT EXISTS heya_relationships AS
 SELECT id AS observation,entity_id,provider,kind,external,language,revision,observed,
        edge.1 AS relation,edge.2 AS scheme,edge.3 AS target_kind,edge.4 AS target
 FROM heya_evidence FINAL ARRAY JOIN edges AS edge";

pub(super) async fn init(db: &ClickHouse) -> Result<()> {
    db.execute(include_str!("evidence.sql"), vec![]).await?;
    db.execute(RELATIONS, vec![]).await?;
    db.execute(
        "CREATE VIEW IF NOT EXISTS heya_provider_metrics AS
        SELECT provider,kind,count() AS observations,uniqExact(entity_id) AS entities,
        sum(length(body)) AS json_bytes,max(observed) AS last_observed
        FROM heya_evidence FINAL GROUP BY provider,kind",
        vec![],
    )
    .await
}

pub async fn enabled(pool: &PgPool) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT hybrid FROM service_identity")
        .fetch_one(pool)
        .await?)
}

pub async fn configure(pool: &PgPool, enable: bool) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(18293431,4)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE service_identity SET hybrid=$1")
        .bind(enable)
        .execute(&mut *tx)
        .await?;
    if enable {
        sqlx::query("UPDATE task_schedule SET next_run=coalesce(next_run,now()) WHERE name='clickhouse_flush'")
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

// The caller supplies only typed UUIDs from PostgreSQL. Verify the raw
// serialization before decoding and refuse partially restored evidence.
async fn read(db: &ClickHouse, refs: &[(Uuid, Vec<u8>)]) -> Result<BTreeMap<Uuid, String>> {
    let mut result = BTreeMap::new();
    for chunk in refs.chunks(64) {
        let ids = chunk
            .iter()
            .map(|(id, _)| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id,body FROM heya_evidence FINAL WHERE id IN ({ids}) FORMAT JSONEachRow"
        );
        let data = db.query(&sql, &[], vec![]).await?;
        for line in data.lines() {
            #[derive(serde::Deserialize)]
            struct Row {
                id: Uuid,
                body: String,
            }
            let row: Row = serde_json::from_str(line)?;
            result.insert(row.id, row.body);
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

pub async fn facts(
    refs: &[(Uuid, Vec<u8>)],
) -> Result<BTreeMap<Uuid, crate::catalog::model::Facts>> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let db = ClickHouse::connect()?;
    let docs = tokio::time::timeout(Duration::from_secs(3), read(&db, refs))
        .await
        .context("timed out retrieving source evidence")??;
    docs.into_iter()
        .map(|(id, s)| Ok((id, serde_json::from_str(&s)?)))
        .collect()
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
    let db = ClickHouse::connect()?;
    let mut conn = pool.acquire().await?.detach();
    ensure!(
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(18293431,4)")
            .fetch_one(&mut conn)
            .await?,
        "another evidence transfer is running"
    );
    if !enabled(pool).await? {
        return Ok(0);
    }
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
    let mut conn = pool.acquire().await?.detach();
    ensure!(
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(18293431,4)")
            .fetch_one(&mut conn)
            .await?,
        "another evidence transfer is running"
    );
    if restore {
        ensure!(
            !enabled(pool).await?,
            "disable hybrid transfers before restoring"
        )
    }
    let mut after = None::<Uuid>;
    let mut count = 0;
    loop {
        let refs:Vec<(Uuid,Vec<u8>)>=sqlx::query_as("SELECT archive_id,archive_sha FROM source_record
            WHERE archive_id IS NOT NULL AND ($1::uuid IS NULL OR archive_id>$1) ORDER BY archive_id LIMIT 32")
            .bind(after).fetch_all(&mut conn).await?;
        if refs.is_empty() {
            break;
        }
        let mut docs = read(&db, &refs).await?;
        for (id, _) in refs {
            if restore {
                let body: Value =
                    serde_json::from_str(&docs.remove(&id).context("missing evidence")?)?;
                sqlx::query(
                    "UPDATE source_record SET
                    document=CASE WHEN facts IS NULL THEN $2 ELSE document END,
                    facts=CASE WHEN facts IS NOT NULL THEN $2 END,archive_id=NULL,archive_sha=NULL
                    WHERE archive_id=$1",
                )
                .bind(id)
                .bind(&body)
                .execute(&mut conn)
                .await?;
            }
            after = Some(id);
            count += 1;
        }
    }
    Ok(count)
}
