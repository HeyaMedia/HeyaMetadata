//! TheXEM's numbering of a series: where each episode sits in it, and the
//! seasons that it makes. The episodes stay in the provider's season; a mapped
//! season is a second numbering of them and is kept under a negative number.
use std::collections::{BTreeMap, HashMap};

use super::super::{Tx, anime_sources, model::*};
use super::order::{self, Address, Listed, Order, Slot};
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
    let listed = listed(tx, show, links).await?;
    let title: String = sqlx::query_scalar("SELECT title FROM items WHERE id=$1")
        .bind(show)
        .fetch_one(&mut **tx)
        .await?;
    let placed = match order::arrange(&listed, &addresses(links)) {
        Order::Placed(placed) => placed,
        Order::Same => BTreeMap::new(),
        Order::Shared((season, number)) => {
            tracing::info!(
                show,
                title,
                season,
                number,
                "TheXEM puts two episodes on one place"
            );
            BTreeMap::new()
        }
        Order::Gap(season) => {
            tracing::info!(show, title, season, "TheXEM leaves a season out");
            BTreeMap::new()
        }
    };
    let changed = number(tx, show, links, &listed, &placed).await?;
    let seasons = mapped(tx, show, links, &listed, &placed).await?;
    if changed + seasons > 0 {
        let held: Vec<i32> = sqlx::query_scalar(
            "SELECT $1 UNION ALL SELECT item_id FROM seasons WHERE show_id=$1 AND number<0",
        )
        .bind(show)
        .fetch_all(&mut **tx)
        .await?;
        items::changed_many(tx, &held).await?;
    }
    Ok(merged + changed + seasons)
}

fn slot(link: &Link, scheme: &str) -> Option<Slot> {
    let place = link.placements.iter().find(|p| p.scheme == scheme)?;
    Some((place.season, place.episode.parse().ok()?))
}

/// The rows of a map, by TVDB number.
fn addresses(links: &[Link]) -> BTreeMap<Slot, Address> {
    links
        .iter()
        .filter(|link| link.relation == "placement")
        .filter_map(|link| {
            let address = Address {
                scene: slot(link, "scene"),
                anidb: slot(link, "anidb"),
            };
            Some((slot(link, "tvdb")?, address))
        })
        .collect()
}

/// The episodes of a show. One without a TVDB number of its own is taken for
/// the one that TVDB has at its provider's number.
async fn listed(tx: &mut Tx<'_>, show: i32, links: &[Link]) -> Result<Vec<Listed>> {
    let rows: Vec<(i32, i32, i32, Option<i32>, Option<i32>)> = sqlx::query_as(
        "SELECT e.item_id,s.number,e.number,t.season,t.number
         FROM seasons s JOIN episodes e ON e.season_id=s.item_id
         LEFT JOIN LATERAL (
           SELECT min(n.season) AS season,min(n.number::int) AS number FROM episode_numbers n
           WHERE n.episode_id=e.item_id AND n.provider='tvdb' AND n.ordering='tvdb'
             AND n.number ~ '^[0-9]{1,6}$' HAVING count(*)=1
         ) t ON true
         WHERE s.show_id=$1 AND s.number>=0 AND e.number>=0 ORDER BY s.number,e.number,e.item_id",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let single = order::one_season(rows.iter().map(|row| (row.1, row.2)));
    // A show with one season counts it as TVDB counts absolute positions.
    let absolute: BTreeMap<i32, Slot> = links
        .iter()
        .filter(|link| link.relation == "placement")
        .filter_map(|link| {
            let tvdb = link.placements.iter().find(|p| p.scheme == "tvdb")?;
            let position = tvdb.absolute.as_deref()?.parse().ok()?;
            Some((position, slot(link, "tvdb").filter(|slot| slot.0 > 0)?))
        })
        .collect();
    Ok(rows
        .into_iter()
        .map(|(id, season, number, tvdb_season, tvdb_number)| Listed {
            id,
            own: (season, number),
            tvdb: tvdb_season.zip(tvdb_number).or_else(|| {
                if single && season > 0 {
                    absolute.get(&number).copied()
                } else {
                    Some((season, number))
                }
            }),
        })
        .collect())
}

/// Write down every number that the map has for an episode, and under the
/// ordering `thexem` the one that is shown.
async fn number(
    tx: &mut Tx<'_>,
    show: i32,
    links: &[Link],
    listed: &[Listed],
    placed: &BTreeMap<i32, Slot>,
) -> Result<u64> {
    let rows: BTreeMap<Slot, &Link> = links
        .iter()
        .filter(|link| link.relation == "placement")
        .filter_map(|link| Some((slot(link, "tvdb")?, link)))
        .collect();
    let (mut episode, mut ordering, mut season, mut number) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut add = |id: i32, order: String, (at, value): (i32, String)| {
        episode.push(id);
        ordering.push(order);
        season.push(at);
        number.push(value);
    };
    for one in listed {
        if let Some(&(season, number)) = placed.get(&one.id) {
            add(one.id, "thexem".into(), (season, number.to_string()));
        }
        let Some(link) = one.tvdb.and_then(|slot| rows.get(&slot)) else {
            continue;
        };
        for place in &link.placements {
            add(
                one.id,
                place.scheme.clone(),
                (place.season, place.episode.clone()),
            );
            if let Some(absolute) = &place.absolute {
                add(
                    one.id,
                    format!("{} absolute", place.scheme),
                    (0, absolute.clone()),
                );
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

/// One item for each season that the map makes, `-1` for the first.
async fn mapped(
    tx: &mut Tx<'_>,
    show: i32,
    links: &[Link],
    listed: &[Listed],
    placed: &BTreeMap<i32, Slot>,
) -> Result<u64> {
    let rows: Vec<order::Row> = listed
        .iter()
        .map(|e| (e.id, e.own, placed.get(&e.id).copied()))
        .collect();
    let parts = order::seasons(&rows).new;
    if parts.is_empty() {
        return Ok(0);
    }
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
    for part in parts {
        let season = match held.get(&part) {
            Some(&season) => season,
            None => {
                let key = format!("{show}/thexem/{part}");
                let title = format!("Season {part}");
                let season = items::find_or_create(tx, "season", &title, &[("show", &key)]).await?;
                sqlx::query(
                    "INSERT INTO seasons(item_id,show_id,number) VALUES($1,$2,$3)
                     ON CONFLICT DO NOTHING",
                )
                .bind(season)
                .bind(show)
                .bind(-part)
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
        .bind(placed.values().filter(|slot| slot.0 == part).count() as i32)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed > before {
            items::changed(tx, season).await?;
        }
        // Anime Lists names the AniDB entry that starts where the season does.
        let Some(start) = listed
            .iter()
            .find(|e| placed.get(&e.id) == Some(&(part, 1)))
            .and_then(|e| e.tvdb)
        else {
            continue;
        };
        // One that runs on through TVDB's seasons starts at an absolute number.
        let absolute = links
            .iter()
            .filter(|link| slot(link, "tvdb") == Some(start))
            .flat_map(|link| &link.placements)
            .find(|place| place.scheme == "tvdb")
            .and_then(|place| place.absolute.as_deref());
        let starts = |place: &Placement| match place.scheme.as_str() {
            "tvdb" => place.season == start.0 && place.episode == start.1.to_string(),
            "absolute" => Some(place.episode.as_str()) == absolute,
            // TMDB's first season counts as the whole series does.
            "tmdb" => place.season == 1 && Some(place.episode.as_str()) == absolute,
            _ => false,
        };
        let mut entries = lists
            .iter()
            .flat_map(|(_, facts)| &facts.links)
            .filter(|l| l.relation == "cour" && l.placements.iter().any(starts))
            .filter_map(|l| l.external_ids.get("anidb"));
        if let Some(entry) = entries.next()
            && entries.all(|other| other == entry)
        {
            // TVDB's season of this number may hold it, without an episode.
            let added = sqlx::query(
                "INSERT INTO external_ids AS x(item_id,kind,provider,value)
                 VALUES($1,'season','anidb',$2)
                 ON CONFLICT (kind,provider,value) DO UPDATE SET item_id=excluded.item_id
                 WHERE x.item_id<>excluded.item_id
                   AND EXISTS (SELECT FROM seasons s WHERE s.item_id=x.item_id
                     AND s.show_id=$3 AND s.number>0)
                   AND NOT EXISTS (SELECT FROM episodes e WHERE e.season_id=x.item_id)",
            )
            .bind(season)
            .bind(entry)
            .bind(show)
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
