//! What each provider sent, kept in PostgreSQL as gzip bytes: only the newest
//! answer for a provider, kind, external ID and language.

use super::ClickHouse;
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::io::{Read, Write};
use uuid::Uuid;

fn pack(body: &[u8]) -> Result<Vec<u8>> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(body)?;
    Ok(gzip.finish()?)
}

fn unpack(body: &[u8]) -> Result<String> {
    let mut text = String::new();
    GzDecoder::new(body).read_to_string(&mut text)?;
    Ok(text)
}

fn checksum(body: &str) -> Vec<u8> {
    Sha256::digest(body.as_bytes()).to_vec()
}

/// Keep the answer to a published request. An equal answer writes nothing.
pub(super) async fn capture(conn: &mut PgConnection, generation: Uuid, body: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO provider_answer AS a(provider,kind,external,language,checksum,body)
         SELECT provider,kind,external,language,$2,$3 FROM source_record
         WHERE generation=$1 AND entity_id IS NOT NULL AND state='ready'
           AND provider NOT IN ('acoustid','youtube','lrclib')
           AND kind NOT IN ('album_preview','track_video')
         ON CONFLICT(provider,kind,external,language) DO UPDATE
           SET received=now(),checksum=excluded.checksum,body=excluded.body
           WHERE a.checksum<>excluded.checksum",
    )
    .bind(generation)
    .bind(checksum(body))
    .bind(pack(body.as_bytes())?)
    .execute(conn)
    .await?;
    Ok(())
}

/// The newest answer for one record at a provider, in any language.
pub(crate) async fn newest(
    pool: &PgPool,
    provider: &str,
    kind: &str,
    external: &str,
) -> Result<Option<String>> {
    let body: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT body FROM provider_answer WHERE provider=$1 AND kind=$2 AND external=$3
         ORDER BY received DESC LIMIT 1",
    )
    .bind(provider)
    .bind(kind)
    .bind(external)
    .fetch_optional(pool)
    .await?;
    body.map(|body| unpack(&body)).transpose()
}

/// The newest answer from a provider about a Heya record.
pub(super) async fn about(pool: &PgPool, provider: &str, entity: Uuid) -> Result<Option<String>> {
    let body: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT a.body FROM source_record s
         JOIN provider_answer a USING(provider,kind,external,language)
         WHERE s.entity_id=$1 AND s.provider=$2 ORDER BY a.received DESC LIMIT 1",
    )
    .bind(entity)
    .bind(provider)
    .fetch_optional(pool)
    .await?;
    body.map(|body| unpack(&body)).transpose()
}

pub(crate) async fn save_movie(conn: &mut PgConnection, id: Uuid, body: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO movie_answer(id,checksum,body) VALUES($1,$2,$3) ON CONFLICT(id) DO NOTHING",
    )
    .bind(id)
    .bind(checksum(body))
    .bind(pack(body.as_bytes())?)
    .execute(conn)
    .await?;
    Ok(())
}

/// The movie response that a source record points at.
pub(crate) async fn movie(pool: &PgPool, id: Uuid, hash: &[u8]) -> Result<crate::movies::Movie> {
    let body: Vec<u8> = sqlx::query_scalar("SELECT body FROM movie_answer WHERE id=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .context("missing movie response")?;
    let text = unpack(&body)?;
    ensure!(checksum(&text) == hash, "movie response checksum mismatch");
    Ok(serde_json::from_str(&text)?)
}

pub(super) async fn check_movies(conn: &mut PgConnection, refs: &[(Uuid, Vec<u8>)]) -> Result<()> {
    for (id, hash) in refs {
        let body: Vec<u8> = sqlx::query_scalar("SELECT body FROM movie_answer WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .context("missing movie response")?;
        ensure!(
            checksum(&unpack(&body)?) == *hash,
            "movie response checksum mismatch"
        );
    }
    Ok(())
}

async fn exists(db: &ClickHouse, table: &str) -> Result<bool> {
    let text = db
        .query(
            "SELECT count() FROM system.tables WHERE database=currentDatabase()
             AND name={name:String} FORMAT TSVRaw",
            &[("name", table)],
            vec![],
        )
        .await?;
    Ok(text.trim() == "1")
}

#[derive(Deserialize)]
struct Old {
    provider: String,
    #[serde(default)]
    entity_id: String,
    kind: String,
    external: String,
    language: String,
    observed: String,
    body: String,
}

/// A query parameter, which ClickHouse reads in escaped form.
fn escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

/// Insert a page of old answers. A newer saved answer stays.
async fn insert(conn: &mut PgConnection, rows: &[&Old]) -> Result<u64> {
    let mut bodies = Vec::with_capacity(rows.len());
    for row in rows {
        bodies.push(pack(row.body.as_bytes())?);
    }
    Ok(sqlx::query(
        "INSERT INTO provider_answer AS a(provider,kind,external,language,received,checksum,body)
         SELECT DISTINCT ON (provider,kind,external,language)
                provider,kind,external,language,coalesce(nullif(observed,'')::timestamptz,now()),checksum,body
         FROM unnest($1::text[],$2::text[],$3::text[],$4::text[],$5::text[],$6::bytea[],$7::bytea[])
              r(provider,kind,external,language,observed,checksum,body)
         ORDER BY provider,kind,external,language,nullif(observed,'')::timestamptz DESC NULLS LAST
         ON CONFLICT(provider,kind,external,language) DO UPDATE
           SET received=excluded.received,checksum=excluded.checksum,body=excluded.body
           WHERE a.checksum<>excluded.checksum AND a.received<excluded.received",
    )
    .bind(rows.iter().map(|r| r.provider.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.external.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.language.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.observed.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| checksum(&r.body)).collect::<Vec<_>>())
    .bind(bodies)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Answers that were still waiting to be delivered when the queue was retired.
async fn drain(pool: &PgPool) -> Result<u64> {
    let mut count = 0;
    loop {
        let mut tx = pool.begin().await?;
        let rows: Vec<(i64, String, String, String, String, String, String, String)> =
            sqlx::query_as(
                "SELECT seq,provider,kind,external,language,observed::text,representation,body
                 FROM archive_pending ORDER BY seq LIMIT 100 FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await?;
        if rows.is_empty() {
            return Ok(count);
        }
        let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        let answers: Vec<Old> = rows
            .into_iter()
            .filter(|r| r.6 == "upstream" && super::safe(&r.7))
            .map(|r| Old {
                provider: r.1,
                entity_id: String::new(),
                kind: r.2,
                external: r.3,
                language: r.4,
                observed: r.5,
                body: r.7,
            })
            .collect();
        count += insert(&mut tx, &answers.iter().collect::<Vec<_>>()).await?;
        sqlx::query("DELETE FROM archive_pending WHERE seq=ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
}

async fn copy_answers(pool: &PgPool, db: &ClickHouse) -> Result<()> {
    let mut after: (String, Uuid, String, String, String) =
        sqlx::query_as("SELECT provider,entity_id,kind,external,language FROM answer_copy")
            .fetch_optional(pool)
            .await?
            .unwrap_or_default();
    let (mut read, mut written, mut skipped) = (0_u64, 0_u64, 0_u64);
    loop {
        let entity = after.1.to_string();
        let params = [
            ("provider", escaped(&after.0)),
            ("entity", entity),
            ("kind", escaped(&after.2)),
            ("external", escaped(&after.3)),
            ("language", escaped(&after.4)),
        ];
        let params: Vec<_> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let data = db
            .query(
                // Pick the rows before reading their bodies, which are large.
                "SELECT provider,entity_id,kind,external,language,observed,body
                 FROM heya_provider WHERE representation='upstream'
                   AND (provider,entity_id,kind,external,language,seq) IN (
                       SELECT provider,entity_id,kind,external,language,max(seq)
                       FROM heya_provider WHERE representation='upstream'
                         AND (provider,entity_id,kind,external,language)>
                             ({provider:String},{entity:UUID},{kind:String},{external:String},{language:String})
                       GROUP BY provider,entity_id,kind,external,language
                       ORDER BY provider,entity_id,kind,external,language LIMIT 200)
                 ORDER BY provider,entity_id,kind,external,language
                 LIMIT 1 BY provider,entity_id,kind,external,language FORMAT JSONEachRow",
                &params,
                vec![],
            )
            .await?;
        let rows = data
            .lines()
            .map(serde_json::from_str::<Old>)
            .collect::<Result<Vec<_>, _>>()?;
        let Some(last) = rows.last() else { break };
        after = (
            last.provider.clone(),
            last.entity_id.parse()?,
            last.kind.clone(),
            last.external.clone(),
            last.language.clone(),
        );
        let safe: Vec<_> = rows.iter().filter(|r| super::safe(&r.body)).collect();
        read += rows.len() as u64;
        skipped += (rows.len() - safe.len()) as u64;
        let mut tx = pool.begin().await?;
        written += insert(&mut tx, &safe).await?;
        sqlx::query(
            "INSERT INTO answer_copy(provider,entity_id,kind,external,language) VALUES($1,$2,$3,$4,$5)
             ON CONFLICT(singleton) DO UPDATE SET provider=excluded.provider,entity_id=excluded.entity_id,
               kind=excluded.kind,external=excluded.external,language=excluded.language",
        )
        .bind(&after.0)
        .bind(after.1)
        .bind(&after.2)
        .bind(&after.3)
        .bind(&after.4)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if read % 10_000 < 200 {
            println!(
                "Answers: {read} read, {written} written, {skipped} with credentials left out"
            );
        }
    }
    println!("Answers: {read} read, {written} written, {skipped} with credentials left out");
    Ok(())
}

async fn copy_movies(pool: &PgPool, db: &ClickHouse) -> Result<()> {
    #[derive(Deserialize)]
    struct Row {
        id: Uuid,
        body: String,
    }
    let mut after = Uuid::nil();
    let mut count = 0;
    loop {
        let data = db
            .query(
                "SELECT id,body FROM heya_movie WHERE id>{after:UUID}
                 ORDER BY id LIMIT 1 BY id LIMIT 100 FORMAT JSONEachRow",
                &[("after", &after.to_string())],
                vec![],
            )
            .await?;
        let mut tx = pool.begin().await?;
        let mut last = None;
        for line in data.lines() {
            let row: Row = serde_json::from_str(line)?;
            save_movie(&mut tx, row.id, &row.body).await?;
            last = Some(row.id);
            count += 1;
        }
        tx.commit().await?;
        let Some(id) = last else { break };
        after = id;
    }
    println!("Movie responses: {count} copied");
    Ok(())
}

/// Copy the old tables. It can be stopped and run again.
pub(super) async fn copy(pool: &PgPool, restart: bool) -> Result<()> {
    let db = ClickHouse::connect()?;
    if restart {
        sqlx::query("DELETE FROM answer_copy").execute(pool).await?;
    }
    println!("Queued answers: {} written", drain(pool).await?);
    if exists(&db, "heya_provider").await? {
        copy_answers(pool, &db).await?;
    }
    if exists(&db, "heya_movie").await? {
        copy_movies(pool, &db).await?;
    }
    if exists(&db, "heya_anidb_title").await? {
        let titles = crate::catalog::anime::titles::copy(pool, &db).await?;
        println!("AniDB titles: {titles} copied");
    }
    Ok(())
}

/// Compare random old answers, and every movie pointer, by checksum.
pub(super) async fn check(pool: &PgPool, sample: u32) -> Result<()> {
    let db = ClickHouse::connect()?;
    let data = db
        .query(
            "SELECT provider,kind,external,language,observed,body FROM heya_provider
             WHERE representation='upstream' AND (provider,entity_id,kind,external,language) IN
               (SELECT provider,entity_id,kind,external,language FROM heya_provider
                WHERE representation='upstream' ORDER BY rand() LIMIT {n:UInt32})
             ORDER BY provider,entity_id,kind,external,language,seq DESC
             LIMIT 1 BY provider,entity_id,kind,external,language FORMAT JSONEachRow",
            &[("n", &sample.to_string())],
            vec![],
        )
        .await?;
    let (mut equal, mut newer, mut skipped, mut wrong) = (0, 0, 0, 0);
    for line in data.lines() {
        let old: Old = serde_json::from_str(line)?;
        if !super::safe(&old.body) {
            skipped += 1;
            continue;
        }
        let saved: Option<(Vec<u8>, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT checksum,body,coalesce(received>=nullif($5,'')::timestamptz,true)
             FROM provider_answer WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4",
        )
        .bind(&old.provider)
        .bind(&old.kind)
        .bind(&old.external)
        .bind(&old.language)
        .bind(&old.observed)
        .fetch_optional(pool)
        .await?;
        match saved {
            Some((hash, body, later)) if checksum(&unpack(&body)?) == hash => {
                if hash == checksum(&old.body) {
                    equal += 1;
                } else if later {
                    newer += 1;
                } else {
                    wrong += 1;
                }
            }
            _ => wrong += 1,
        }
    }
    println!(
        "Answers: {equal} equal, {newer} replaced by a newer one, {skipped} left out, {wrong} wrong or missing"
    );
    let movies: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(
        "SELECT archive_id,movie_sha FROM source_record
         WHERE archive_id IS NOT NULL AND movie_sha IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    check_movies(&mut *pool.acquire().await?, &movies).await?;
    println!("Movie responses: {} verified", movies.len());
    ensure!(wrong == 0, "{wrong} saved answers differ");
    Ok(())
}
