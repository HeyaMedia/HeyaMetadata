//! TheXEM's numbering of a series: where each episode sits in it, and the
//! seasons of its own that it splits a single season into. The episodes stay in
//! the provider's season; a mapped season is a second numbering of them and is
//! kept under a negative season number.
use std::collections::{BTreeMap, HashMap};

use super::super::{Tx, anime_sources, model::*};
use super::order;
use crate::{items, sources};
use anyhow::Result;

/// Place the episodes of a show as TheXEM numbers them, and keep an item for
/// each mapped season. `facts` are of the answer being stored, by `provider`.
pub(in crate::catalog) async fn place(
    tx: &mut Tx<'_>,
    show: i32,
    facts: &Facts,
    provider: &str,
) -> Result<u64> {
    let merged = super::merged::place(tx, show).await?;
    let kept;
    let links = if provider == "thexem" {
        &facts.links
    } else {
        // Episodes that arrive later need the mapping that is already here.
        let source: Option<(i32, String)> = sqlx::query_as(concat!(
            "SELECT id,key FROM sources WHERE item_id=$1 AND provider='thexem' AND ",
            crate::sources::has_answer!("sources")
        ))
        .bind(show)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((source, tvdb)) = source else {
            return Ok(merged);
        };
        let Some(body) = sources::body(tx, source).await? else {
            return Ok(merged);
        };
        let Some(found) = super::xem(&tvdb, &serde_json::from_slice(&body)?) else {
            return Ok(merged);
        };
        kept = found.links;
        &kept
    };
    let changed = number(tx, show, links).await?;
    Ok(merged + changed + mapped(tx, show).await?)
}

async fn number(tx: &mut Tx<'_>, show: i32, links: &[Link]) -> Result<u64> {
    let rows: Vec<&Link> = links.iter().filter(|l| l.relation == "placement").collect();
    let (mut seasons, mut numbers, mut absolutes) = (Vec::new(), Vec::new(), Vec::new());
    for link in &rows {
        let tv = link.placements.iter().find(|p| p.scheme == "tvdb");
        seasons.push(tv.map(|p| p.season));
        numbers.push(tv.and_then(|p| p.episode.parse::<i32>().ok()));
        absolutes.push(tv.and_then(|p| p.absolute.as_deref()?.parse::<i32>().ok()));
    }
    // A show with one season counts it as TVDB counts absolute positions.
    let found: Vec<(i32, i32)> = sqlx::query_as(
        "WITH one AS (SELECT count(*)=1 AS yes FROM seasons WHERE show_id=$1 AND number>0)
         SELECT w.n::int,e.item_id FROM one,
           unnest($2::int[],$3::int[],$4::int[]) WITH ORDINALITY w(season,episode,absolute,n)
         JOIN seasons s ON s.show_id=$1 JOIN episodes e ON e.season_id=s.item_id
         WHERE s.number=CASE WHEN (SELECT yes FROM one) AND w.season>0 AND w.absolute IS NOT NULL
             THEN 1 ELSE w.season END
           AND e.number=CASE WHEN (SELECT yes FROM one) AND w.season>0 AND w.absolute IS NOT NULL
             THEN w.absolute ELSE w.episode END",
    )
    .bind(show)
    .bind(seasons)
    .bind(numbers)
    .bind(absolutes)
    .fetch_all(&mut **tx)
    .await?;
    if found.is_empty() {
        return Ok(0);
    }
    let (mut episode, mut ordering, mut season, mut number) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (row, id) in found {
        for place in &rows[row as usize - 1].placements {
            episode.push(id);
            ordering.push(place.scheme.clone());
            season.push(place.season);
            number.push(place.episode.clone());
            if let Some(absolute) = &place.absolute {
                episode.push(id);
                ordering.push(format!("{} absolute", place.scheme));
                season.push(0);
                number.push(absolute.clone());
            }
        }
    }
    let changed: Vec<i32> = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($2::int[],$3::text[],$4::int[],$5::text[])
             w(episode_id,ordering,season,number)
         ), del AS (
           DELETE FROM episode_numbers n USING episodes e, seasons s
           WHERE s.show_id=$1 AND e.season_id=s.item_id AND n.episode_id=e.item_id
             AND n.provider='thexem' AND NOT EXISTS (SELECT FROM want w
               WHERE (w.episode_id,w.ordering,w.season,w.number)
                 =(n.episode_id,n.ordering,n.season,n.number))
           RETURNING n.episode_id
         ), ins AS (
           INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
           SELECT episode_id,'thexem',ordering,season,number FROM want
           ON CONFLICT DO NOTHING RETURNING episode_id
         ) SELECT episode_id FROM del UNION SELECT episode_id FROM ins",
    )
    .bind(show)
    .bind(episode)
    .bind(ordering)
    .bind(season)
    .bind(number)
    .fetch_all(&mut **tx)
    .await?;
    if !changed.is_empty() {
        items::changed_many(tx, &changed).await?;
    }
    Ok(changed.len() as u64)
}

/// The TheXEM placements of the episodes of a show's first season, by episode.
pub(in crate::catalog) fn placements(
    rows: impl Iterator<Item = (i32, String, i32, String)>,
) -> BTreeMap<i32, Vec<Placement>> {
    let mut found = BTreeMap::<(i32, String), Placement>::new();
    for (episode, ordering, season, number) in rows {
        let (scheme, absolute) = match ordering.strip_suffix(" absolute") {
            Some(scheme) => (scheme.to_owned(), true),
            None => (ordering, false),
        };
        let place = found
            .entry((episode, scheme.clone()))
            .or_insert_with(|| Placement {
                scheme,
                season,
                episode: String::new(),
                absolute: None,
            });
        if absolute {
            place.absolute = Some(number);
        } else {
            place.season = season;
            place.episode = number;
        }
    }
    let mut episodes = BTreeMap::<i32, Vec<Placement>>::new();
    for ((episode, _), place) in found {
        episodes.entry(episode).or_default().push(place);
    }
    episodes
}

/// One item for each mapped season, `-1` for the first.
async fn mapped(tx: &mut Tx<'_>, show: i32) -> Result<u64> {
    let count: Option<i32> = sqlx::query_scalar(
        "SELECT episode_count FROM shows WHERE item_id=$1 AND anime AND season_count=1",
    )
    .bind(show)
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    let Some(count) = count else {
        return Ok(0);
    };
    let rows: Vec<(i32, String, i32, String)> = sqlx::query_as(
        "SELECT n.episode_id,n.ordering,n.season,n.number FROM seasons s
         JOIN episodes e ON e.season_id=s.item_id
         JOIN episode_numbers n ON n.episode_id=e.item_id AND n.provider='thexem'
         WHERE s.show_id=$1 AND s.number=1",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let episodes = placements(rows.into_iter());
    let listed: Vec<&[Placement]> = episodes.values().map(Vec::as_slice).collect();
    let Some(parts) = order::split(&listed, count) else {
        return Ok(0);
    };
    let held: HashMap<i32, i32> = sqlx::query_as::<_, (i32, i32)>(
        "SELECT -number,item_id FROM seasons WHERE show_id=$1 AND number<0",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();
    let mut changed = 0;
    let lists = anime_sources::saved(tx, show).await?;
    for part in &parts {
        let season = match held.get(&part.season) {
            Some(&season) => season,
            None => {
                let key = format!("{show}/thexem/{}", part.season);
                let title = format!("Season {}", part.season);
                let season = items::find_or_create(tx, "season", &title, &[("show", &key)]).await?;
                sqlx::query(
                    "INSERT INTO seasons(item_id,show_id,number) VALUES($1,$2,$3)
                     ON CONFLICT DO NOTHING",
                )
                .bind(season)
                .bind(show)
                .bind(-part.season)
                .execute(&mut **tx)
                .await?;
                items::changed(tx, season).await?;
                changed += 1;
                season
            }
        };
        let before = changed;
        changed += sqlx::query(
            "UPDATE seasons SET episode_count=$2 WHERE item_id=$1
               AND episode_count IS DISTINCT FROM $2",
        )
        .bind(season)
        .bind(part.last - part.first + 1)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed > before {
            items::changed(tx, season).await?;
        }
        // Anime Lists names the AniDB entry that starts where the part does.
        let Some(start) = episodes
            .values()
            .filter_map(|places| {
                let tv = places.iter().find(|p| p.scheme == "tvdb")?;
                (tv.absolute.as_deref()?.parse() == Ok(part.first)).then_some(tv)
            })
            .next()
        else {
            continue;
        };
        let mut entries = lists
            .iter()
            .flat_map(|(_, facts)| &facts.links)
            .filter(|l| {
                l.relation == "cour"
                    && l.placements
                        .iter()
                        .any(|p| p.season == start.season && p.episode == start.episode)
            })
            .filter_map(|l| l.external_ids.get("anidb"));
        if let Some(entry) = entries.next()
            && entries.all(|other| other == entry)
        {
            let added = sqlx::query(
                "INSERT INTO external_ids(item_id,kind,provider,value)
                 VALUES($1,'season','anidb',$2) ON CONFLICT DO NOTHING",
            )
            .bind(season)
            .bind(entry)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if added > 0 {
                items::changed(tx, season).await?;
                changed += added;
            }
        }
    }
    Ok(changed)
}
