//! The artist page of a shop that each album answer names. A shop album carries
//! only the artist's name, and several artists may share it.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use super::extras;
use crate::sources::SourceKey;

/// The artist page that an album's answer names, and its number of songs.
fn page_of(provider: &str, body: &Value) -> Option<(String, Option<i32>)> {
    let (artist, tracks) = match provider {
        "deezer" => (&body["artist"]["id"], &body["nb_tracks"]),
        "apple" => {
            let album = body["results"]
                .as_array()?
                .iter()
                .find(|row| row["wrapperType"] == "collection")?;
            (&album["artistId"], &album["trackCount"])
        }
        _ => return None,
    };
    let page = artist.as_u64().filter(|id| *id > 0)?.to_string();
    let tracks = tracks.as_i64().and_then(|n| i32::try_from(n).ok());
    Some((page, tracks.filter(|n| *n > 0)))
}

/// Note the page of an album whose answer is being kept, in the transaction
/// that keeps it. A shop can move an album to another page. A source that was
/// asked by number has no item until its answer is applied, and is noted then.
pub(crate) async fn note(
    tx: &mut Transaction<'_, Postgres>,
    source_id: i32,
    body: &[u8],
) -> Result<()> {
    let source: Option<(i32, String, String)> = sqlx::query_as(
        "SELECT item_id,provider,key FROM sources
         WHERE id=$1 AND item_id IS NOT NULL AND section='release'
           AND provider IN ('deezer','apple')
           AND length(key) BETWEEN 1 AND 32",
    )
    .bind(source_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((release, provider, album)) = source else {
        return Ok(());
    };
    let Some((page, tracks)) = serde_json::from_slice(body)
        .ok()
        .and_then(|body| page_of(&provider, &body))
    else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO shop_albums(provider,album,page,release_id,tracks) VALUES($1,$2,$3,$4,$5)
         ON CONFLICT (provider,album) DO UPDATE
           SET page=excluded.page,release_id=excluded.release_id,tracks=excluded.tracks
           WHERE (shop_albums.page,shop_albums.release_id,shop_albums.tracks)
               IS DISTINCT FROM (excluded.page,excluded.release_id,excluded.tracks)",
    )
    .bind(provider)
    .bind(album)
    .bind(page)
    .bind(release)
    .bind(tracks)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Read the pages of albums from the kept answers, from where the last run
/// stopped. No shop is asked, and a row that is there stays.
pub(crate) async fn fill(pool: &PgPool, limit: Option<i64>) -> Result<()> {
    const BATCH: i64 = 500;
    let start = Instant::now();
    let (mut read, mut added, mut broken) = (0i64, 0u64, 0u64);
    loop {
        let take = limit.map_or(BATCH, |limit| (limit - read).min(BATCH));
        if take <= 0 {
            break;
        }
        let mut tx = pool.begin().await?;
        let after: i32 = sqlx::query_scalar("SELECT after_source FROM shop_fill FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        let rows: Vec<(i32, i32, String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT s.id,s.item_id,s.provider,s.key,a.body
             FROM sources s JOIN answers a ON a.source_id=s.id
             WHERE s.id>$1 AND s.section='release' AND s.provider IN ('deezer','apple')
               AND s.item_id IS NOT NULL
             ORDER BY s.id LIMIT $2",
        )
        .bind(after)
        .bind(take)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = rows.last().map(|row| row.0) else {
            break;
        };
        read += i64::try_from(rows.len())?;
        let (mut providers, mut albums, mut pages) = (Vec::new(), Vec::new(), Vec::new());
        let (mut releases, mut tracks) = (Vec::new(), Vec::new());
        for (source, item, provider, album, body) in rows {
            // One damaged answer must not stop every later run at this place.
            let Ok(body) = crate::sources::unpack(&body) else {
                broken += 1;
                println!("source {source}: the kept answer cannot be unpacked");
                continue;
            };
            let Some((page, count)) = serde_json::from_slice(&body)
                .ok()
                .and_then(|body| page_of(&provider, &body))
            else {
                continue;
            };
            if album.len() > 32 {
                continue;
            }
            providers.push(provider);
            albums.push(album);
            pages.push(page);
            releases.push(item);
            tracks.push(count);
        }
        added += sqlx::query(
            "INSERT INTO shop_albums(provider,album,page,release_id,tracks)
             SELECT * FROM unnest($1::text[],$2::text[],$3::text[],$4::int[],$5::int[])
             ON CONFLICT (provider,album) DO UPDATE SET tracks=excluded.tracks
               WHERE shop_albums.tracks IS NULL AND excluded.tracks IS NOT NULL",
        )
        .bind(providers)
        .bind(albums)
        .bind(pages)
        .bind(releases)
        .bind(tracks)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE shop_fill SET after_source=$1")
            .bind(last)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        println!(
            "through source {last} · {read} answers read · {added} albums added · {} s",
            start.elapsed().as_secs()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    fill_lists(
        pool,
        limit.map(|limit| limit - read),
        start,
        &mut added,
        &mut broken,
    )
    .await?;
    println!("{added} albums added or completed · {broken} broken");
    Ok(())
}

/// The albums of the kept Apple artist pages, whose rows name their artist.
/// Deezer lists are not read: a row names no artist, and a page also lists
/// albums of others that its artist only appears on.
async fn fill_lists(
    pool: &PgPool,
    limit: Option<i64>,
    start: Instant,
    added: &mut u64,
    broken: &mut u64,
) -> Result<()> {
    const BATCH: i64 = 100;
    let mut read = 0i64;
    loop {
        let take = limit.map_or(BATCH, |limit| (limit - read).min(BATCH));
        if take <= 0 {
            break;
        }
        let mut tx = pool.begin().await?;
        let after: i32 = sqlx::query_scalar("SELECT after_list FROM shop_fill FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        let rows: Vec<(i32, String, Vec<u8>)> = sqlx::query_as(
            "SELECT s.id,s.key,a.body FROM sources s JOIN answers a ON a.source_id=s.id
             WHERE s.id>$1 AND s.provider='apple' AND s.section='artist'
             ORDER BY s.id LIMIT $2",
        )
        .bind(after)
        .bind(take)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = rows.last().map(|row| row.0) else {
            break;
        };
        read += i64::try_from(rows.len())?;
        let (mut albums, mut pages) = (Vec::new(), Vec::new());
        for (source, artist, body) in rows {
            let Ok(body) = crate::sources::unpack(&body) else {
                *broken += 1;
                println!("source {source}: the kept answer cannot be unpacked");
                continue;
            };
            let key = SourceKey::new("apple", "artist", &artist, "und");
            let Some(facts) = serde_json::from_slice(&body)
                .ok()
                .and_then(|body| extras::parse(&key, &body))
            else {
                continue;
            };
            for link in facts.links {
                if link.relation != "store_release" {
                    continue;
                }
                let (Some(album), Some(credit)) = (link.target, link.credits.into_iter().next())
                else {
                    continue;
                };
                // A compilation says nothing about an artist.
                if credit.name.eq_ignore_ascii_case("Various Artists") || album.value.len() > 32 {
                    continue;
                }
                let Some(page) = credit.id.filter(|id| (1..=32).contains(&id.len())) else {
                    continue;
                };
                albums.push(album.value);
                pages.push(page);
            }
        }
        *added += sqlx::query(
            "INSERT INTO shop_albums(provider,album,page,release_id)
             SELECT 'apple',u.album,u.page,x.item_id
             FROM unnest($1::text[],$2::text[]) u(album,page)
             JOIN external_ids x ON x.kind='release' AND x.provider='apple' AND x.value=u.album
             ON CONFLICT (provider,album) DO NOTHING",
        )
        .bind(albums)
        .bind(pages)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE shop_fill SET after_list=$1")
            .bind(last)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        println!(
            "apple lists through source {last} · {read} read · {added} albums · {} s",
            start.elapsed().as_secs()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}
