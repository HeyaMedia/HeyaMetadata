//! An explicit daily import. Discovery never sends a user's query to AniDB.
use crate::catalog::lookup::name_key;
use anyhow::{Context, Result, ensure};
use heya_metadata_api::AnimeTitle;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{io::Read, path::Path, time::Duration};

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
    let mut r = reqwest::Client::builder()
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
        r.status() == reqwest::StatusCode::OK,
        "AniDB title download incomplete"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= COMPRESSED,
            "AniDB archive too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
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
    sqlx::query("DELETE FROM anidb_title")
        .execute(&mut *tx)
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
        .execute(&mut *tx)
        .await?;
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

pub async fn find(pool: &PgPool, q: &str) -> sqlx::Result<Vec<AnimeTitle>> {
    sqlx::query_as(
        "WITH hits AS (
          SELECT DISTINCT ON (aid) aid,title,language FROM anidb_title WHERE normalized=$1
          ORDER BY aid,(category='main') DESC,language,title LIMIT 25
        )
        SELECT h.aid::text AS anidb,h.title AS matched,h.language,
          coalesce((SELECT title FROM anidb_title t WHERE t.aid=h.aid AND category='main'
                    ORDER BY title LIMIT 1),h.title) AS title,
          ARRAY(SELECT DISTINCT d.source FROM claim c JOIN dependency d ON d.target=c.entity_id
                JOIN entity e ON e.id=d.source AND e.kind='anime' AND NOT e.retired
                JOIN projection p ON p.entity_id=e.id
                WHERE c.kind='anime_entry' AND c.scheme='anidb' AND c.value=h.aid::text
                AND p.links @> jsonb_build_array(jsonb_build_object('relation','cour','entity_id',c.entity_id))
                ORDER BY d.source) AS series
        FROM hits h ORDER BY h.aid"
    ).bind(name_key(q)).fetch_all(pool).await
}
