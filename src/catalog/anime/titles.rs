//! An explicit daily import. Discovery never sends a user's query to AniDB.
use crate::{items, response_body, sources, terms};
use anyhow::{Context, Result, ensure};
use heya_metadata_api::AnimeTitle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
    time::Duration,
};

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

/// Entry, title, language tag and type of title.
type Row = (String, String, String, &'static str);

fn rows(bytes: &[u8]) -> Result<Vec<Row>> {
    let mut xml = Vec::new();
    let bytes = if bytes.starts_with(&[31, 139]) {
        flate2::read::GzDecoder::new(bytes)
            .take((EXPANDED + 1) as u64)
            .read_to_end(&mut xml)?;
        &xml[..]
    } else {
        bytes
    };
    ensure!(bytes.len() <= EXPANDED, "AniDB title index is too large");
    let dump: Dump = quick_xml::de::from_reader(bytes).context("invalid AniDB title XML")?;
    let mut titles = Vec::new();
    for anime in dump.anime {
        ensure!(anime.id > 0, "invalid AniDB entry");
        for t in anime.title {
            let name = t.value.trim();
            if name.is_empty() || name.len() > 2048 || t.role.len() > 32 || t.lang.len() > 32 {
                continue;
            }
            let language = match t.lang.as_str() {
                "x-jat" => "ja-Latn",
                "x-zht" => "zh-Latn",
                "x-kot" => "ko-Latn",
                "x-unk" => "",
                other => other,
            };
            let kind = match t.role.as_str() {
                "main" => "main",
                "official" => "translation",
                _ => "alias",
            };
            titles.push((
                anime.id.to_string(),
                name.to_owned(),
                language.to_owned(),
                kind,
            ));
        }
    }
    titles.sort_unstable();
    titles.dedup();
    ensure!(!titles.is_empty(), "no usable AniDB titles");
    Ok(titles)
}

async fn download() -> Result<Vec<u8>> {
    let response = crate::loopback::guard(reqwest::Client::builder().no_proxy())
        .user_agent(crate::movies::ANIDB_USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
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

/// The source that keeps the newest list.
const SECTION: &str = "anime_titles";

pub async fn sync(pool: &PgPool, file: Option<&Path>) -> Result<Imported> {
    let mut tx = pool.begin().await?;
    let id = sources::request(&mut tx, None, "anidb", SECTION, "dump", "und").await?;
    let mut bytes = Vec::new();
    if let Some(path) = file {
        std::fs::File::open(path)?
            .take((EXPANDED + 1) as u64)
            .read_to_end(&mut bytes)?;
        tx.commit().await?;
    } else {
        // Reserve BEFORE the request. Even errors and simultaneous workers
        // consume this day's single attempt. Respect provider-wide bans and
        // space its start with HTTP detail lookups.
        let reserved = sqlx::query(
            "WITH gate AS (
               SELECT provider FROM providers WHERE provider='anidb' AND NOT paused
                 AND next_start_at<=clock_timestamp()
                 AND coalesce(blocked_until<=clock_timestamp(),true) FOR UPDATE
             ), attempt AS (
               UPDATE sources SET state='ready',checked_at=now(),retry_at=NULL
               WHERE id=$1 AND (checked_at IS NULL OR checked_at<=now()-interval '24 hours')
                 AND EXISTS (SELECT FROM gate) RETURNING id)
             UPDATE providers SET next_start_at=clock_timestamp()+interval_ms*interval '1 millisecond'
             WHERE provider='anidb' AND EXISTS (SELECT FROM attempt)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if reserved == 0 {
            // Nothing is committed, so no worker ever sees a waiting row.
            tx.rollback().await?;
            return Ok(Imported {
                changed: false,
                titles: kept(pool).await?,
            });
        }
        tx.commit().await?;
        bytes = download().await?;
    }
    let (data, bytes) = tokio::task::spawn_blocking(move || (rows(&bytes), bytes)).await?;
    let data = data?;
    let titles = i32::try_from(data.len())?;
    if file.is_none() {
        let previous = kept(pool).await?;
        ensure!(
            titles >= 1000 && titles >= previous / 10 * 9,
            "incomplete AniDB index"
        );
    }
    let checksum = Sha256::digest(&bytes).to_vec();
    let same: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM answers WHERE source_id=$1 AND checksum=$2)",
    )
    .bind(id)
    .bind(checksum)
    .fetch_one(pool)
    .await?;
    if !same {
        apply(pool, &data).await?;
        // Kept last, so that an interrupted import is applied again.
        let mut tx = pool.begin().await?;
        sources::answer(&mut tx, id, &bytes).await?;
        sources::finish(&mut tx, id, sources::Finish::Ready).await?;
        tx.commit().await?;
    }
    Ok(Imported {
        changed: !same,
        titles,
    })
}

/// How many titles the kept list has.
async fn kept(pool: &PgPool) -> Result<i32> {
    let id: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM sources WHERE provider='anidb' AND section=$1 AND key='dump'",
    )
    .bind(SECTION)
    .fetch_optional(pool)
    .await?;
    let Some(id) = id else {
        return Ok(0);
    };
    let Some(body) = sources::body(&mut *pool.acquire().await?, id).await? else {
        return Ok(0);
    };
    Ok(i32::try_from(rows(&body)?.len())?)
}

/// An item for each entry that none stands for, then the titles that differ.
async fn apply(pool: &PgPool, data: &[Row]) -> Result<()> {
    let mut entries = BTreeMap::<&str, (u8, &str)>::new();
    for (entry, title, language, kind) in data {
        let rank = match (*kind, language.as_str()) {
            ("translation", "en") => 0,
            ("main", _) => 1,
            _ => 2,
        };
        let name = entries.entry(entry).or_insert((rank, title));
        if rank < name.0 {
            *name = (rank, title);
        }
    }
    let ids: Vec<&str> = entries.keys().copied().collect();
    let held: BTreeSet<String> = sqlx::query_scalar(
        "SELECT value FROM external_ids
         WHERE kind IN ('show','season') AND provider='anidb' AND value=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let new: Vec<(&str, [(&str, &str); 1])> = entries
        .iter()
        .filter(|(entry, _)| !held.contains(**entry))
        .map(|(entry, name)| (name.1, [("anidb", *entry)]))
        .collect();
    // Each ID takes a lock, and the lock table holds a few thousand.
    for chunk in new.chunks(1000) {
        let wanted: Vec<(&str, &[(&str, &str)])> = chunk
            .iter()
            .map(|(name, ids)| (*name, ids.as_slice()))
            .collect();
        let mut tx = pool.begin().await?;
        let made = items::find_or_create_many(&mut tx, "anime", &wanted).await?;
        items::changed_many(&mut tx, &made).await?;
        tx.commit().await?;
    }

    let mut tx = pool.begin().await?;
    let mut languages = BTreeMap::<&str, Option<i16>>::new();
    for row in data {
        if !languages.contains_key(row.2.as_str()) {
            let id = match row.2.as_str() {
                "" => None,
                code => Some(terms::id(&mut tx, "language", code, code).await?),
            };
            languages.insert(&row.2, id);
        }
    }
    let changed: Vec<i32> = sqlx::query_scalar(
        "WITH want AS MATERIALIZED (
           SELECT x.item_id,w.language_id,w.type,w.title
           FROM unnest($1::text[],$2::int2[],$3::text[],$4::text[])
             w(entry,language_id,type,title)
           JOIN external_ids x ON x.kind IN ('show','season') AND x.provider='anidb'
             AND x.value=w.entry
         ), del AS (
           DELETE FROM titles t WHERE t.item_id IN (SELECT item_id FROM want)
             AND t.provider='anidb' AND NOT EXISTS (SELECT FROM want w
               WHERE w.item_id=t.item_id AND w.type=t.type AND w.title=t.title
                 AND w.language_id IS NOT DISTINCT FROM t.language_id)
           RETURNING item_id
         ), ins AS (
           INSERT INTO titles(item_id,language_id,position,is_primary,provider,type,title)
           SELECT w.item_id,w.language_id,1,w.type<>'alias','anidb',w.type,w.title FROM want w
           WHERE NOT EXISTS (SELECT FROM titles t WHERE t.item_id=w.item_id
             AND t.provider='anidb' AND t.type=w.type AND t.title=w.title
             AND t.language_id IS NOT DISTINCT FROM w.language_id)
           RETURNING item_id
         )
         SELECT item_id FROM del UNION SELECT item_id FROM ins",
    )
    .bind(data.iter().map(|r| r.0.as_str()).collect::<Vec<_>>())
    .bind(
        data.iter()
            .map(|r| languages.get(r.2.as_str()).copied().flatten())
            .collect::<Vec<_>>(),
    )
    .bind(data.iter().map(|r| r.3).collect::<Vec<_>>())
    .bind(data.iter().map(|r| r.1.as_str()).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    if !changed.is_empty() {
        items::changed_many(&mut tx, &changed).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Entries whose title is exactly the query, with the series that have them.
pub async fn find(pool: &PgPool, q: &str) -> sqlx::Result<Vec<AnimeTitle>> {
    sqlx::query_as(
        "WITH hits AS (
           SELECT DISTINCT ON (x.value) x.value AS anidb,t.title AS matched,
             coalesce(l.code,'') AS language,i.id,i.uuid,i.title AS name,i.kind::text AS kind
           FROM titles t JOIN items i ON i.id=t.item_id
           JOIN external_ids x ON x.item_id=i.id AND x.kind=i.kind AND x.provider='anidb'
           LEFT JOIN terms l ON l.id=t.language_id
           WHERE fold(t.title)=fold($1) AND t.provider='anidb' AND i.kind IN ('show','season')
           ORDER BY x.value,(t.type='main') DESC,l.code,t.title
           LIMIT 25
         )
         SELECT h.anidb,h.matched,h.language,
           coalesce((SELECT t.title FROM titles t WHERE t.item_id=h.id AND t.provider='anidb'
             AND t.type='main' ORDER BY t.title LIMIT 1),h.name) AS title,
           -- A show that only the title list names is not a series yet.
           ARRAY(SELECT i.uuid FROM items i
             WHERE i.id=coalesce((SELECT show_id FROM seasons WHERE item_id=h.id),h.id)
               AND EXISTS (SELECT FROM external_ids x WHERE x.item_id=i.id
                 AND x.provider IN ('tmdb','tvdb'))) AS series
         FROM hits h ORDER BY h.anidb",
    )
    .bind(q)
    .fetch_all(pool)
    .await
}
