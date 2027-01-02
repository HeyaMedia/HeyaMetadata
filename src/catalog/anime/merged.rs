//! Later seasons of a show whose provider keeps every episode in season 1.
//!
//! The episodes stay where they are and are numbered for their season too. An
//! AniDB entry says how many there are and when the first and last were aired.
use crate::{items, sources};
use anyhow::Result;
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::collections::HashMap;

type Tx<'a> = Transaction<'a, Postgres>;

/// How many episodes an entry has, and its first and last air date.
type Run = (i32, String, String);

pub(super) async fn place(tx: &mut Tx<'_>, show: i32) -> Result<u64> {
    // Season, its number and AniDB entry, which the season that TheXEM maps to
    // this number may hold, for season 1 and each later season
    // that has no episodes of its own.
    let seasons: Vec<(i32, i32, String)> = sqlx::query_as(
        "SELECT s.item_id,s.number,min(x.value) FROM shows w
         JOIN seasons s ON s.show_id=w.item_id
         JOIN seasons m ON m.show_id=s.show_id AND abs(m.number)=s.number
         JOIN external_ids x ON x.item_id=m.item_id AND x.kind='season' AND x.provider='anidb'
         WHERE w.item_id=$1 AND w.anime AND w.season_count=1 AND s.number>0
           AND (s.number=1 OR NOT EXISTS (SELECT FROM episodes e WHERE e.season_id=s.item_id))
         GROUP BY s.item_id,s.number HAVING count(DISTINCT x.value)=1",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    if !seasons.iter().any(|s| s.1 > 1) || !seasons.iter().any(|s| s.1 == 1) {
        return Ok(0);
    }
    let runs = runs(tx, show).await?;
    // A later season cannot start among the episodes of the first.
    let Some(first) = seasons
        .iter()
        .find(|s| s.1 == 1)
        .and_then(|s| runs.get(&s.2))
        .map(|run| run.0)
    else {
        return Ok(0);
    };
    let (mut items_of, mut numbers, mut counts, mut starts, mut ends) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (season, number, entry) in seasons.iter().filter(|s| s.1 > 1) {
        if let Some((count, start, end)) = runs.get(entry) {
            items_of.push(*season);
            numbers.push(*number);
            counts.push(*count);
            starts.push(start.as_str());
            ends.push(end.as_str());
        }
    }
    // A season is placed only where exactly one run of episodes fits it.
    let found: Vec<(i32, i32, i32, i32)> = sqlx::query_as(
        r"WITH eps AS (
           SELECT e.number,CASE WHEN i.date ~ '^\d{4}-\d\d-\d\d$' THEN i.date::date END AS aired
           FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
           WHERE s.show_id=$1 AND s.number=1
         )
         SELECT w.item,w.season,min(a.number),w.count
         FROM unnest($3::int[],$4::int[],$5::int[],$6::text[],$7::text[])
           w(item,season,count,first,last)
         JOIN eps a ON a.number>$2 AND abs(a.aired-w.first::date)<=1
         JOIN eps b ON b.number=a.number+w.count-1 AND abs(b.aired-w.last::date)<=1
         WHERE (SELECT count(*) FROM eps q WHERE q.number BETWEEN a.number AND b.number)=w.count
         GROUP BY w.item,w.season,w.count HAVING count(*)=1",
    )
    .bind(show)
    .bind(first)
    .bind(items_of)
    .bind(numbers)
    .bind(counts)
    .bind(starts)
    .bind(ends)
    .fetch_all(&mut **tx)
    .await?;
    let overlap = found.iter().any(|a| {
        found
            .iter()
            .any(|b| a.0 != b.0 && a.2 < b.2 + b.3 && b.2 < a.2 + a.3)
    });
    if overlap {
        return Ok(0);
    }
    let mut changed = 0;
    for (season, number, start, count) in found {
        let episodes: Vec<i32> = sqlx::query_scalar(
            "INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
             SELECT e.item_id,'anime_lists','anime_lists',$2,(e.number-$3+1)::text
             FROM seasons s JOIN episodes e ON e.season_id=s.item_id
             WHERE s.show_id=$1 AND s.number=1 AND e.number>=$3 AND e.number<$3+$4
             ON CONFLICT DO NOTHING RETURNING episode_id",
        )
        .bind(show)
        .bind(number)
        .bind(start)
        .bind(count)
        .fetch_all(&mut **tx)
        .await?;
        if !episodes.is_empty() {
            sqlx::query("UPDATE seasons SET episode_count=$2 WHERE item_id=$1")
                .bind(season)
                .bind(count)
                .execute(&mut **tx)
                .await?;
            items::changed_many(tx, &episodes).await?;
            items::changed(tx, season).await?;
            changed += episodes.len() as u64;
        }
    }
    Ok(changed)
}

/// The finished entries of a show as Kitsu lists them, by AniDB ID.
async fn runs(tx: &mut Tx<'_>, show: i32) -> Result<HashMap<String, Run>> {
    let listed: Vec<(i32, String)> = sqlx::query_as(concat!(
        "SELECT id,key FROM sources WHERE item_id=$1 AND provider='kitsu' AND ",
        crate::sources::has_answer!("sources")
    ))
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let mut found = HashMap::new();
    for (source, key) in listed {
        let (Some(entry), Some(body)) = (key.split('/').nth(1), sources::body(tx, source).await?)
        else {
            continue;
        };
        let value: Value = serde_json::from_slice(&body)?;
        let about = &value["data"]["attributes"];
        if let (Some(count), Some(start), Some(end)) = (
            about["episodeCount"]
                .as_i64()
                .filter(|n| (1..=2000).contains(n)),
            about["startDate"].as_str(),
            about["endDate"].as_str(),
        ) {
            found.insert(entry.to_owned(), (count as i32, start.into(), end.into()));
        }
    }
    Ok(found)
}
