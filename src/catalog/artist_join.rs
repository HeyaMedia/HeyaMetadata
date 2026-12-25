//! Join a store's artist record to the MusicBrainz artist that it is. There is
//! no way back in the service: before each join the rows that it destroys or
//! moves go to a file, with a script that puts them back by hand.
//!
//! It joins the pairs that a file lists, one pair of UUIDs a line, and the
//! shop's own artists that `shop_proof` shows to be a MusicBrainz artist of
//! their name, by a command or, once it is switched on, by the task. Without
//! the file and the switch it does nothing.

use super::shop_proof;
use crate::items;
use anyhow::{Context, Result};
use sqlx::{PgPool, Postgres, Transaction};
use std::{collections::HashSet, path::PathBuf, time::Instant};
use uuid::Uuid;

/// Pairs of one run. The task comes round every two minutes.
const AT_MOST: usize = 20;

/// Jobs that wait, above which a run leaves the database to them.
const BUSY: i64 = 20;

/// How to put a pair back.
const RESTORE: &str = include_str!("artist_restore.sql");

/// Shop artists looked at by one run of the task.
const LOOKED_AT: usize = 500;

/// From the end of one round of the task to the next.
const ROUND: std::time::Duration = std::time::Duration::from_secs(86400);

/// Joins of one transaction, with a pause after it.
const PORTION: usize = 10;

fn import(name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".cache/heya/import").join(name))
}

fn directory() -> Option<PathBuf> {
    import("artist-merge-before")
}

pub(crate) async fn join(pool: &PgPool) -> Result<u64> {
    Ok(listed(pool).await? + arrived(pool).await?)
}

/// New shop artists, a few at a time and round again, so that one whose proof
/// comes later is seen too. Only with a file `on` in its directory.
async fn arrived(pool: &PgPool) -> Result<u64> {
    let Some(directory) = import("shop-artists") else {
        return Ok(0);
    };
    if !tokio::fs::try_exists(directory.join("on")).await? {
        return Ok(0);
    }
    let next = directory.join("next");
    let at = tokio::fs::read_to_string(&next).await.unwrap_or_default();
    // After the last, the next round waits a day: the old ones are done, and a
    // proof that comes late need not be seen within minutes.
    if at == "apple\t"
        && let Ok(written) = tokio::fs::metadata(&next).await?.modified()
        && written.elapsed().is_ok_and(|since| since < ROUND)
    {
        return Ok(0);
    }
    let mut at = match at.trim_end().split_once('\t') {
        Some((provider, page)) => (provider.to_owned(), page.to_owned()),
        None => ("apple".to_owned(), String::new()),
    };
    let pages = shop_artists(pool, &mut at, LOOKED_AT).await?;
    let found = proven(pool, &pages, AT_MOST).await?;
    let joined = apply(pool, &directory, &found).await?;
    tokio::fs::write(&next, format!("{}\t{}", at.0, at.1)).await?;
    Ok(joined)
}

/// A shop's own artist and the MusicBrainz artist that it is.
struct Found {
    name: String,
    provider: String,
    page: String,
    store: Uuid,
    artist: Uuid,
    albums: usize,
    namesakes: i64,
    example: [String; 5],
}

/// An artist without a MusicBrainz record that has one ID, that of a shop page.
#[derive(sqlx::FromRow)]
struct ShopArtist {
    id: i32,
    uuid: Uuid,
    name: String,
    provider: String,
    page: String,
}

/// Those of these records that are shop artists with albums noted for their page.
async fn shop_artists_of(pool: &PgPool, records: &[Uuid]) -> Result<Vec<ShopArtist>> {
    Ok(sqlx::query_as(
        "SELECT i.id,i.uuid,i.title AS name,x.provider,x.value AS page
         FROM items i JOIN external_ids x ON x.item_id=i.id
         WHERE i.uuid=ANY($1) AND x.kind='artist' AND x.provider IN ('apple','deezer')
           AND NOT EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
           AND NOT EXISTS (SELECT FROM external_ids y
               WHERE y.item_id=i.id AND (y.provider,y.value)<>(x.provider,x.value))
           AND EXISTS (SELECT FROM shop_albums s WHERE s.provider=x.provider AND s.page=x.value)",
    )
    .bind(records)
    .fetch_all(pool)
    .await?)
}

/// The next shop artists with albums noted for their page, from `at`, which
/// moves on and starts again after the last.
async fn shop_artists(
    pool: &PgPool,
    at: &mut (String, String),
    count: usize,
) -> Result<Vec<ShopArtist>> {
    let pages: Vec<ShopArtist> = sqlx::query_as(
        "SELECT i.id,i.uuid,i.title AS name,x.provider,x.value AS page
         FROM external_ids x JOIN items i ON i.id=x.item_id
         WHERE x.kind='artist' AND x.provider=$1 AND x.value>$2
           AND NOT EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
           AND NOT EXISTS (SELECT FROM external_ids y
               WHERE y.item_id=i.id AND (y.provider,y.value)<>(x.provider,x.value))
           AND EXISTS (SELECT FROM shop_albums s WHERE s.provider=x.provider AND s.page=x.value)
         ORDER BY x.value LIMIT $3",
    )
    .bind(&at.0)
    .bind(&at.1)
    .bind(i64::try_from(count)?)
    .fetch_all(pool)
    .await?;
    match pages.last() {
        Some(last) if pages.len() == count => at.1.clone_from(&last.page),
        _ => {
            let other = if at.0 == "apple" { "deezer" } else { "apple" };
            *at = (other.to_owned(), String::new());
        }
    }
    Ok(pages)
}

/// Those that the albums of their page prove, at most `most`.
async fn proven(pool: &PgPool, pages: &[ShopArtist], most: usize) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    for shop in pages {
        if found.len() == most {
            break;
        }
        let started = Instant::now();
        let owner =
            shop_proof::owner(pool, shop.id, &shop.name, &shop.provider, &shop.page).await?;
        let taken = started.elapsed();
        if taken.as_secs() >= 1 {
            let ms = taken.as_millis() as u64;
            tracing::warn!(name = %shop.name, page = %shop.page, ms, "slow to judge a shop artist");
        }
        let Some(owner) = owner else {
            continue;
        };
        // An artist with a page of that shop keeps the two apart.
        let artist: Option<Uuid> = sqlx::query_scalar(
            "SELECT i.uuid FROM items i WHERE i.id=$1 AND NOT EXISTS
               (SELECT FROM external_ids x WHERE x.item_id=i.id AND x.provider=$2)",
        )
        .bind(owner.artist)
        .bind(&shop.provider)
        .fetch_optional(pool)
        .await?;
        if let Some(artist) = artist {
            found.push(Found {
                name: shop.name.clone(),
                provider: shop.provider.clone(),
                page: shop.page.clone(),
                store: shop.uuid,
                artist,
                albums: owner.albums,
                namesakes: owner.namesakes,
                example: owner.example,
            });
        }
    }
    Ok(found)
}

/// Join them, a portion in one transaction, after their rows are in a file.
async fn apply(pool: &PgPool, directory: &std::path::Path, found: &[Found]) -> Result<u64> {
    if found.is_empty() {
        return Ok(0);
    }
    tokio::fs::create_dir_all(directory).await?;
    tokio::fs::write(directory.join("restore.sql"), RESTORE).await?;
    let mut joined = 0;
    for (number, portion) in found.chunks(PORTION).enumerate() {
        if number > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let mut tx = pool.begin().await?;
        for shop in portion {
            joined += u64::from(one(&mut tx, directory, shop.store, shop.artist).await?);
        }
        tx.commit().await?;
    }
    Ok(joined)
}

/// Say which shop artists are MusicBrainz artists, and join them with `into`,
/// the new directory for the rows that stood before.
pub(crate) async fn join_shop_artists(
    pool: &PgPool,
    into: Option<&std::path::Path>,
    limit: Option<usize>,
    only: Option<&std::path::Path>,
) -> Result<()> {
    // Each line's first ID is a shop artist, as in the list this prints.
    let only: Option<Vec<Uuid>> = match only {
        Some(file) => Some(
            tokio::fs::read_to_string(file)
                .await
                .context("the list of shop artists cannot be read")?
                .lines()
                .filter_map(|line| line.split('\t').find_map(|field| field.parse().ok()))
                .collect(),
        ),
        None => None,
    };
    if let Some(directory) = into {
        tokio::fs::create_dir(directory)
            .await
            .context("the rows go to a new directory")?;
    }
    let limit = limit.unwrap_or(usize::MAX);
    let (mut looked, mut found) = (0, Vec::new());
    if let Some(records) = &only {
        let pages = shop_artists_of(pool, records).await?;
        looked = pages.len();
        found = proven(pool, &pages, limit).await?;
    }
    for provider in ["apple", "deezer"].iter().filter(|_| only.is_none()) {
        let mut at = ((*provider).to_owned(), String::new());
        while at.0 == *provider && found.len() < limit {
            let pages = shop_artists(pool, &mut at, LOOKED_AT).await?;
            looked += pages.len();
            let more = limit - found.len();
            found.extend(proven(pool, &pages, more).await?);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    println!(
        "name\tshop\tpage\talbums\tnamesakes\tshop title\trelease\tsongs\tdate\tmatched\tshop artist\tartist"
    );
    for one in &found {
        let example = one
            .example
            .clone()
            .map(|text| text.replace(['\t', '\n'], " "));
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            one.name,
            one.provider,
            one.page,
            one.albums,
            one.namesakes,
            example.join("\t"),
            one.store,
            one.artist
        );
    }
    let joined = match into {
        Some(directory) => apply(pool, directory, &found).await?,
        None => 0,
    };
    eprintln!(
        "{looked} shop artists looked at, {} proven, {joined} joined",
        found.len()
    );
    Ok(())
}

/// The pairs that the file lists.
async fn listed(pool: &PgPool) -> Result<u64> {
    let Some(directory) = directory() else {
        return Ok(0);
    };
    let Ok(list) = tokio::fs::read_to_string(directory.join("pairs.tsv")).await else {
        return Ok(0);
    };
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT FROM river_job WHERE state='available' AND kind<>'maintenance'
             AND scheduled_at<=now() LIMIT $1) w",
    )
    .bind(BUSY + 1)
    .fetch_one(pool)
    .await?;
    if waiting > BUSY {
        return Ok(0);
    }
    let failed_path = directory.join("failed.tsv");
    let mut failed = tokio::fs::read_to_string(&failed_path)
        .await
        .unwrap_or_default();
    let skip: HashSet<Uuid> = failed
        .lines()
        .filter_map(|line| line.split('\t').next()?.parse().ok())
        .collect();
    tokio::fs::write(directory.join("restore.sql"), RESTORE).await?;
    let started = Instant::now();
    let mut joined = 0;
    for line in list.lines() {
        if joined as usize == AT_MOST {
            break;
        }
        let mut fields = line.split('\t').map(str::parse::<Uuid>);
        let (Some(Ok(store)), Some(Ok(artist))) = (fields.next(), fields.next()) else {
            continue;
        };
        if skip.contains(&store) {
            continue;
        }
        match pair(pool, &directory, store, artist).await {
            Ok(done) => joined += u64::from(done),
            Err(error) => {
                tracing::warn!(%store, %artist, "could not join artist records: {error:#}");
                failed.push_str(&format!("{store}\t{artist}\t{error}\n"));
                tokio::fs::write(&failed_path, &failed).await?;
            }
        }
    }
    if joined > 0 {
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            joined,
            ms,
            "joined store artists to their MusicBrainz records"
        );
    }
    Ok(joined)
}

/// One pair, or `false` when it is no longer as the list says.
async fn pair(
    pool: &PgPool,
    directory: &std::path::Path,
    store: Uuid,
    artist: Uuid,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let done = one(&mut tx, directory, store, artist).await?;
    tx.commit().await?;
    Ok(done)
}

/// Join one pair in a transaction of the caller.
async fn one(
    tx: &mut Transaction<'_, Postgres>,
    directory: &std::path::Path,
    store: Uuid,
    artist: Uuid,
) -> Result<bool> {
    // The times in the file are compared again when a pair is put back.
    sqlx::query("SET LOCAL timezone='UTC'")
        .execute(&mut **tx)
        .await?;
    let found: Option<(i32, i32)> = sqlx::query_as(
        "SELECT a.id,b.id FROM items a, items b
         WHERE a.uuid=$1 AND b.uuid=$2 AND a.kind='artist' AND b.kind='artist'
           AND NOT EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=a.id)
           AND EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=b.id)
           -- Two records of one store are two artists there.
           AND NOT EXISTS (SELECT FROM external_ids x
               JOIN external_ids y ON y.item_id=b.id AND y.provider=x.provider
               WHERE x.item_id=a.id AND x.provider IN ('apple','deezer','tidal','spotify'))
         FOR UPDATE OF a,b",
    )
    .bind(store)
    .bind(artist)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((from, into)) = found else {
        return Ok(false);
    };
    let before = items::rows_of(tx, from, into).await?;
    let file = directory.join(format!("{store}.json"));
    let part = directory.join(format!("{store}.part"));
    tokio::fs::write(&part, serde_json::to_vec(&before)?).await?;
    tokio::fs::rename(&part, &file)
        .await
        .context("could not keep the rows")?;
    items::merge(tx, from, into).await?;
    // The shop's picture, where the artist has none of its own.
    sqlx::query(
        "UPDATE items i SET image_id=a.id FROM artwork a
         WHERE i.id=$1 AND i.image_id IS NULL AND a.item_id=i.id AND a.id=$2",
    )
    .bind(into)
    .bind(before["from"]["image_id"].as_i64())
    .execute(&mut **tx)
    .await?;
    Ok(true)
}
