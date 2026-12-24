//! Join a store's artist record to the MusicBrainz artist that it is. There is
//! no way back in the service: before each join the rows that it destroys or
//! moves go to a file, with a script that puts them back by hand.
//!
//! It joins only the pairs that a file lists, one pair of UUIDs a line. Without
//! the file it does nothing.

use crate::items;
use anyhow::{Context, Result};
use sqlx::PgPool;
use std::{collections::HashSet, path::PathBuf, time::Instant};
use uuid::Uuid;

/// Pairs of one run. The task comes round every two minutes.
const AT_MOST: usize = 20;

/// Jobs that wait, above which a run leaves the database to them.
const BUSY: i64 = 20;

/// How to put a pair back.
const RESTORE: &str = include_str!("artist_restore.sql");

fn directory() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".cache/heya/import/artist-merge-before"))
}

pub(crate) async fn join(pool: &PgPool) -> Result<u64> {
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
    // The times in the file are compared again when a pair is put back.
    sqlx::query("SET LOCAL timezone='UTC'")
        .execute(&mut *tx)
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
    .fetch_optional(&mut *tx)
    .await?;
    let Some((from, into)) = found else {
        return Ok(false);
    };
    let before = items::rows_of(&mut tx, from, into).await?;
    let file = directory.join(format!("{store}.json"));
    let part = directory.join(format!("{store}.part"));
    tokio::fs::write(&part, serde_json::to_vec(&before)?).await?;
    tokio::fs::rename(&part, &file)
        .await
        .context("could not keep the rows")?;
    items::merge(&mut tx, from, into).await?;
    tx.commit().await?;
    Ok(true)
}
