//! An explicit daily import. Discovery never sends a user's query to AniDB.
use crate::{
    archive::{ClickHouse, catalog_enabled},
    catalog::lookup::name_key,
    response_body,
};
use anyhow::{Context, Result, ensure};
use heya_metadata_api::AnimeTitle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, types::Json};
use std::{io::Read, path::Path, time::Duration};
use uuid::Uuid;

const ARCHIVE: &str = "https://anidb.net/api/anime-titles.xml.gz";
const COMPRESSED: usize = 16 << 20;
const EXPANDED: usize = 64 << 20;

#[derive(Deserialize)]
struct Dump {
    anime: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "@aid")]
    id: i64,
    title: Vec<super::Title>,
}

type Row = (i64, String, String, String, String);

fn rows(mut bytes: Vec<u8>) -> Result<Vec<Row>> {
    if bytes.starts_with(&[31, 139]) {
        let mut xml = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .take((EXPANDED + 1) as u64)
            .read_to_end(&mut xml)?;
        bytes = xml;
    }
    ensure!(bytes.len() <= EXPANDED, "AniDB title index is too large");
    let dump: Dump = quick_xml::de::from_reader(&bytes[..]).context("invalid AniDB title XML")?;
    let mut titles = Vec::new();
    for anime in dump.anime {
        ensure!(anime.id > 0, "invalid AniDB entry");
        for t in anime.title {
            let name = t.value.trim();
            let key = name_key(name);
            if key.is_empty()
                || key.len() > 1500
                || name.len() > 2048
                || t.role.len() > 32
                || t.lang.len() > 32
            {
                continue;
            }
            titles.push((anime.id, name.to_owned(), t.lang, t.role, key));
        }
    }
    titles.sort_unstable();
    titles.dedup();
    ensure!(!titles.is_empty(), "no usable AniDB titles");
    Ok(titles)
}

async fn download() -> Result<Vec<u8>> {
    let response = reqwest::Client::builder()
        .user_agent("heya-media/1.0 anidb-titles-sync")
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .no_gzip()
        .timeout(Duration::from_secs(60))
        .build()?
        .get(ARCHIVE)
        .header("Accept", "application/gzip, application/xml")
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "AniDB title download incomplete"
    );
    response_body::read(response, COMPRESSED)
        .await
        .map_err(|error| match error {
            response_body::Error::TooLarge => anyhow::anyhow!("AniDB archive too large"),
            response_body::Error::Read(error) => error.into(),
        })
}

#[derive(Serialize)]
pub struct Imported {
    pub changed: bool,
    pub titles: i32,
}

pub async fn sync(pool: &PgPool, file: Option<&Path>) -> Result<Imported> {
    // Reserve BEFORE the request. Even errors and simultaneous workers consume
    // this day's single attempt. Importing an operator file needs no request.
    let bytes = if let Some(path) = file {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take((EXPANDED + 1) as u64)
            .read_to_end(&mut bytes)?;
        bytes
    } else {
        let mut tx = pool.begin().await?;
        // The title archive has its own daily attempt budget. Respect
        // provider-wide bans and space its start with HTTP detail lookups.
        let reserved = sqlx::query(
            "WITH gate AS (
               SELECT provider FROM provider_gate WHERE provider='anidb' AND NOT paused
                  AND next_start<=clock_timestamp() FOR UPDATE
             ), attempt AS (
               UPDATE anidb_title_sync SET attempted_at=now()
               WHERE (attempted_at IS NULL OR attempted_at<=now()-interval '24 hours')
                 AND EXISTS (SELECT FROM gate) RETURNING attempted_at)
             UPDATE provider_gate SET next_start=clock_timestamp()+interval_ms*interval '1 millisecond'
             WHERE provider='anidb' AND EXISTS (SELECT FROM attempt)"
        ).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        if reserved == 0 {
            let titles = sqlx::query_scalar("SELECT titles FROM anidb_title_sync")
                .fetch_one(pool)
                .await?;
            return Ok(Imported {
                changed: false,
                titles,
            });
        }
        download().await?
    };
    let data = tokio::task::spawn_blocking(move || rows(bytes)).await??;
    let titles = i32::try_from(data.len())?;
    let mut tx = pool.begin().await?;
    let previous: i32 = sqlx::query_scalar("SELECT titles FROM anidb_title_sync FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(
        file.is_some() || (titles >= 1000 && titles >= previous * 9 / 10),
        "incomplete AniDB index"
    );
    if catalog_enabled() {
        store(&mut tx, &ClickHouse::connect()?, &data).await?;
    } else {
        local(&mut tx, &data).await?;
    }
    sqlx::query("UPDATE anidb_title_sync SET updated_at=now(),titles=$1")
        .bind(titles)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Imported {
        changed: true,
        titles,
    })
}

async fn local(conn: &mut PgConnection, data: &[Row]) -> Result<()> {
    sqlx::query("DELETE FROM anidb_title")
        .execute(&mut *conn)
        .await?;
    for chunk in data.chunks(4000) {
        sqlx::query(
            "INSERT INTO anidb_title(aid,title,language,category,normalized)
            SELECT * FROM unnest($1::bigint[],$2::text[],$3::text[],$4::text[],$5::text[])",
        )
        .bind(chunk.iter().map(|r| r.0).collect::<Vec<_>>())
        .bind(chunk.iter().map(|r| r.1.as_str()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|r| r.2.as_str()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|r| r.3.as_str()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|r| r.4.as_str()).collect::<Vec<_>>())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(crate) async fn init(db: &ClickHouse) -> Result<()> {
    db.execute(
        "CREATE TABLE IF NOT EXISTS heya_anidb_title (
            batch UUID, aid Int64, title String CODEC(ZSTD(5)),language LowCardinality(String),
            category LowCardinality(String),normalized String CODEC(ZSTD(5)))
         ENGINE=MergeTree ORDER BY (batch,normalized,aid)",
        vec![],
    )
    .await
}

async fn verify_batch(db: &ClickHouse, batch: Uuid, count: usize, hash: &[u8]) -> Result<()> {
    // Hash the sorted rows one page at a time. Verification does not need
    // to materialize another complete XML index.
    let mut sha = Sha256::new();
    let mut offset = 0;
    loop {
        let response=db.query(
            "SELECT aid,title,language,category,normalized FROM heya_anidb_title WHERE batch={batch:UUID}
             ORDER BY aid,title,language,category,normalized LIMIT 16000 OFFSET {offset:UInt64}
             SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow",
            &[("batch",&batch.to_string()),("offset",&offset.to_string())],vec![]).await?;
        let start = offset;
        for line in response.lines() {
            let row = serde_json::from_str::<Row>(line)?;
            sha.update(serde_json::to_vec(&row)?);
            offset += 1;
        }
        ensure!(offset <= count, "unexpected AniDB title rows");
        if offset - start < 16000 {
            break;
        }
    }
    ensure!(
        offset == count && sha.finalize().as_slice() == hash,
        "AniDB title index checksum mismatch"
    );
    Ok(())
}

// A completed, verified batch becomes visible with the sync row. Readers can
// finish a lookup against the previous snapshot while a refresh is in flight.
async fn store(conn: &mut PgConnection, db: &ClickHouse, data: &[Row]) -> Result<()> {
    let mut hash = Sha256::new();
    for row in data {
        hash.update(serde_json::to_vec(row)?);
    }
    let sha = hash.finalize().to_vec();
    let old: Option<Uuid> =
        sqlx::query_scalar("SELECT archive_id FROM anidb_title_sync WHERE archive_sha=$1")
            .bind(&sha)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(batch) = old {
        return verify_batch(db, batch, data.len(), &sha).await;
    }
    let batch = Uuid::new_v4();
    for chunk in data.chunks(16000) {
        let mut bytes = Vec::new();
        for (aid, title, lang, category, key) in chunk {
            serde_json::to_writer(&mut bytes, &(batch, aid, title, lang, category, key))?;
            bytes.push(b'\n');
        }
        db.execute(
            "INSERT INTO heya_anidb_title FORMAT JSONCompactEachRow",
            bytes,
        )
        .await?;
    }
    verify_batch(db, batch, data.len(), &sha).await?;
    sqlx::query("UPDATE anidb_title_sync SET archive_id=$1,archive_sha=$2")
        .bind(batch)
        .bind(sha)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub(crate) async fn verify(conn: &mut PgConnection, db: &ClickHouse) -> Result<()> {
    let row: Option<(i32, Uuid, Vec<u8>)> = sqlx::query_as(
        "SELECT titles,archive_id,archive_sha FROM anidb_title_sync WHERE archive_id IS NOT NULL",
    )
    .fetch_optional(conn)
    .await?;
    if let Some((count, batch, sha)) = row {
        verify_batch(db, batch, usize::try_from(count)?, &sha).await?;
    }
    Ok(())
}

async fn matches(batch: Uuid, key: &str) -> Result<Vec<serde_json::Value>> {
    let text = ClickHouse::connect()?
        .query(
            "WITH hits AS (
            SELECT aid, argMin(tuple(title,language),tuple(category!='main',language,title)) AS hit
            FROM heya_anidb_title WHERE batch={batch:UUID} AND normalized={q:String}
            GROUP BY aid ORDER BY aid LIMIT 25)
         SELECT h.aid AS aid,h.hit.1 AS title,h.hit.2 AS language,m.main AS original
         FROM hits h LEFT JOIN (
            SELECT aid,min(title) AS main FROM heya_anidb_title
            WHERE batch={batch:UUID} AND category='main' AND aid IN (SELECT aid FROM hits)
            GROUP BY aid) m ON h.aid=m.aid FORMAT JSONEachRow",
            &[("batch", &batch.to_string()), ("q", key)],
            vec![],
        )
        .await?;
    text.lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

pub async fn find(pool: &PgPool, q: &str) -> sqlx::Result<Vec<AnimeTitle>> {
    let key = name_key(q);
    let (remote, ids) = if catalog_enabled() {
        let batch: Option<Uuid> = sqlx::query_scalar("SELECT archive_id FROM anidb_title_sync")
            .fetch_one(pool)
            .await?;
        let Some(batch) = batch else {
            return Ok(Vec::new());
        };
        let hits = matches(batch, &key)
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        if hits.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT d.source FROM claim c JOIN dependency d ON d.target=c.entity_id
             JOIN entity e ON e.id=d.source AND e.kind='anime' AND NOT e.retired
             WHERE c.kind='anime_entry' AND c.scheme='anidb'
               AND c.value IN (SELECT h->>'aid' FROM jsonb_array_elements($1::jsonb) h)",
        )
        .bind(Json(&hits))
        .fetch_all(pool)
        .await?;
        (Some(Json(hits)), ids)
    } else {
        (None, Vec::new())
    };
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    sqlx::query_as(
        "WITH hits AS (
          (SELECT DISTINCT ON (aid) aid,title,language,NULL::text AS original FROM anidb_title
            WHERE $2::jsonb IS NULL AND normalized=$1
            ORDER BY aid,(category='main') DESC,language,title LIMIT 25)
          UNION ALL SELECT * FROM jsonb_to_recordset($2) r(aid bigint,title text,language text,original text)
        )
        SELECT h.aid::text AS anidb,h.title AS matched,h.language,
          coalesce(nullif(h.original,''),(SELECT title FROM anidb_title t WHERE t.aid=h.aid AND category='main'
                    ORDER BY title LIMIT 1),h.title) AS title,
          ARRAY(SELECT DISTINCT d.source FROM claim c JOIN dependency d ON d.target=c.entity_id
                JOIN entity e ON e.id=d.source AND e.kind='anime' AND NOT e.retired
                JOIN projection p ON p.entity_id=e.id
                WHERE c.kind='anime_entry' AND c.scheme='anidb' AND c.value=h.aid::text
                AND p.links @> jsonb_build_array(jsonb_build_object('relation','cour','entity_id',c.entity_id))
                ORDER BY d.source) AS series
        FROM hits h ORDER BY h.aid"
    ).bind(key).bind(remote).fetch_all(&mut *tx).await
}
