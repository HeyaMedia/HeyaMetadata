//! Find our item for every title of a franchise, by ID only.

use super::pack::{Episodes, Franchise, Medium, Title};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

/// The items that hold any of the asked IDs, with their names, dates and seasons.
pub(super) const ITEMS: &str = "
    SELECT w.kind, w.provider, w.value, i.uuid, i.title, i.date,
           EXISTS (SELECT FROM seasons s WHERE s.show_id = i.id) AS has_seasons,
           EXISTS (SELECT FROM sources r WHERE r.item_id = i.id) AS was_read,
           ARRAY(SELECT fold(n) FROM (SELECT i.title AS n UNION ALL
               SELECT t.title FROM titles t WHERE t.item_id = i.id) names) AS names,
           coalesce((SELECT jsonb_agg(jsonb_build_object('number', s.number, 'uuid', c.uuid,
                   'date', c.date, 'episodes', coalesce((
                       SELECT jsonb_object_agg(p.number, left(o.date, 4)::int)
                       FROM episodes p JOIN items o ON o.id = p.item_id
                       WHERE p.season_id = s.item_id AND o.date IS NOT NULL
                   ), '{}')))
               FROM seasons s JOIN items c ON c.id = s.item_id
               WHERE s.show_id = i.id AND s.number = ANY($4)), '[]')::text AS seasons
    FROM unnest($1::text[], $2::text[], $3::text[]) w(kind, provider, value)
    JOIN external_ids e
      ON e.kind = w.kind::item_kind AND e.provider = w.provider AND e.value = w.value
    JOIN items i ON i.id = e.item_id";

/// The same folding as `fold` in the database, for the names a file gives.
const FOLD: &str = "SELECT n, fold(n) FROM unnest($1::text[]) n";

#[derive(Deserialize, sqlx::FromRow)]
pub(super) struct Row {
    pub kind: String,
    pub provider: String,
    pub value: String,
    pub uuid: Uuid,
    pub title: String,
    pub date: Option<String>,
    pub names: Vec<String>,
    pub has_seasons: bool,
    pub was_read: bool,
    /// JSON, as [`Season`] reads it.
    pub seasons: String,
}

#[derive(Deserialize)]
struct Season {
    number: u32,
    uuid: Uuid,
    date: Option<String>,
    /// The year each episode aired, by its number.
    episodes: HashMap<u32, i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Item {
    Movie(Uuid),
    Show(Uuid),
    Season(Uuid),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    /// From 1, in the order of the file. Refused titles leave a gap.
    pub position: u32,
    pub item: Target,
    pub episodes: Option<(u32, Option<u32>)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Target {
    Item(Item),
    /// An ID we do not know yet, to be asked for like any other lookup.
    NotRead(NotRead),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct NotRead {
    /// `movie` or `tv`, as a lookup names them.
    pub kind: &'static str,
    /// `tmdb`, `imdb` or `tvdb`.
    pub ids: Vec<(&'static str, String)>,
    pub season: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Refusal {
    pub title: String,
    pub reason: String,
}

pub struct ResolvedOrder {
    pub provider: &'static str,
    /// The order's name in its file. The tables find an order by `name`.
    #[allow(dead_code)]
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub position: u32,
    pub entries: Vec<Entry>,
}

pub struct Resolved {
    pub key: String,
    pub name: String,
    pub source: String,
    pub orders: Vec<ResolvedOrder>,
    /// Each title once, however many orders list it.
    pub refused: Vec<Refusal>,
    /// Titles that two IDs vouch for although we name them otherwise, as the
    /// file's name and ours. Each once.
    pub vouched: Vec<(String, String)>,
}

fn kind(medium: Medium) -> (&'static str, &'static str) {
    // The catalogue's kind and the lookup's.
    match medium {
        Medium::Movie => ("movie", "movie"),
        Medium::Tv => ("show", "tv"),
    }
}

/// The IDs of a title, in the order they are trusted.
fn ids(title: &Title) -> Vec<(&'static str, String)> {
    [
        ("tmdb", title.tmdb.map(|id| id.to_string())),
        ("imdb", title.imdb.clone()),
        ("tvdb", title.tvdb.map(|id| id.to_string())),
    ]
    .into_iter()
    .filter_map(|(provider, id)| Some((provider, id?)))
    .collect()
}

/// The names a title may go by. Files add which show or part of one it is, as
/// `Loki (Season 2)` or, for a few episodes, `Doctor Who: The Snowmen`.
fn names(title: &Title) -> Vec<&str> {
    let mut names = vec![title.title.as_str()];
    if title.medium == Medium::Tv {
        if let Some((name, part)) = title.title.rsplit_once(" (")
            && part.ends_with(')')
        {
            names.push(name);
        }
        if title.episodes.is_some()
            && let Some((name, _)) = title.title.split_once(": ")
        {
            names.push(name);
        }
    }
    names
}

fn year(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

/// Whether the file's TMDB ID and one more of its IDs name this item. Two
/// that agree leave no doubt about the item, whatever it is called here.
fn vouched(title: &Title, row: &Row, rows: &HashMap<(&str, &str, &str), &Row>) -> bool {
    let (stored, _) = kind(title.medium);
    let held: Vec<&str> = ids(title)
        .iter()
        .filter(|(provider, id)| {
            rows.get(&(stored, *provider, id.as_str()))
                .is_some_and(|other| other.uuid == row.uuid)
        })
        .map(|(provider, _)| *provider)
        .collect();
    held.contains(&"tmdb") && held.len() > 1
}

/// Whether the item found by an ID is the title the file means. True when only
/// the second ID vouches for it, and not its name.
fn fits(
    title: &Title,
    row: &Row,
    seasons: &[Season],
    folded: &HashMap<String, String>,
    vouched: bool,
) -> Result<bool, String> {
    let named = names(title)
        .iter()
        .filter_map(|name| folded.get(*name))
        .any(|name| !name.is_empty() && row.names.contains(name));
    // A part of a show is dated by its own season or first episode.
    let mut years: Vec<i32> = year(row.date.as_deref()).into_iter().collect();
    let mut part = Vec::new();
    if let Some(season) = title
        .seasons
        .first()
        .and_then(|number| seasons.iter().find(|s| s.number == *number))
    {
        part.extend(year(season.date.as_deref()));
        if let Some(range) = title.episodes {
            part.extend(season.episodes.get(&range.from));
        }
    }
    years.extend(&part);
    // A show that has not been read has no date, or none for the season a
    // title is about. Nothing is bound to it until it is read and dated.
    let unread = !row.has_seasons
        && title.medium == Medium::Tv
        && (years.is_empty() || !title.seasons.is_empty());
    let dated = unread || years.iter().any(|y| (y - title.year).abs() <= 1);
    if named && dated {
        return Ok(false);
    }
    // Another name is taken on two IDs, when the year of what the title is
    // about fits: the season's own, not the show's first.
    let own = if title.seasons.is_empty() {
        &years
    } else {
        &part
    };
    if vouched && own.iter().any(|y| (y - title.year).abs() <= 1) {
        return Ok(true);
    }
    Err(format!(
        "{}: file says {:?} ({}), we have {:?} ({})",
        match (named, dated) {
            (false, false) => "title and year differ",
            (false, true) => "title differs",
            _ => "year differs",
        },
        title.title,
        title.year,
        row.title,
        year(row.date.as_deref()).map_or("no date".into(), |y| y.to_string()),
    ))
}

struct Found {
    entries: Vec<(Target, Option<Episodes>)>,
    /// Our name for it, when two IDs vouch for another one than the file's.
    vouched: Option<String>,
}

/// What one title becomes: its entries, or why it is left out.
fn entries(
    title: &Title,
    rows: &HashMap<(&str, &str, &str), &Row>,
    folded: &HashMap<String, String>,
) -> Result<Found, String> {
    let (stored, asked) = kind(title.medium);
    let ids = ids(title);
    let not_read = || {
        let target = |season| {
            Target::NotRead(NotRead {
                kind: asked,
                ids: ids.clone(),
                season,
            })
        };
        if title.seasons.is_empty() {
            vec![(target(None), None)]
        } else {
            let seasons = title.seasons.iter();
            seasons
                .map(|number| (target(Some(*number)), title.episodes))
                .collect()
        }
    };
    let Some(row) = ids
        .iter()
        .find_map(|(provider, id)| rows.get(&(stored, *provider, id.as_str())))
    else {
        return Ok(Found {
            entries: not_read(),
            vouched: None,
        });
    };
    let seasons: Vec<Season> =
        serde_json::from_str(&row.seasons).map_err(|error| format!("bad season list: {error}"))?;
    let ids_agree = self::vouched(title, row, rows);
    let other = match fits(title, row, &seasons, folded, ids_agree) {
        // A name we only have from a mention says too little to refuse on:
        // reading the item brings its titles, dates and other IDs.
        Err(_) if !row.was_read => {
            return Ok(Found {
                entries: not_read(),
                vouched: None,
            });
        }
        other => other?,
    };
    let vouched = other.then(|| row.title.clone());
    // A show known only by name, from a credit for one, has no seasons yet.
    if !title.seasons.is_empty() && !row.has_seasons {
        return Ok(Found {
            entries: not_read(),
            vouched,
        });
    }
    if title.seasons.is_empty() {
        let item = match title.medium {
            Medium::Movie => Item::Movie(row.uuid),
            Medium::Tv => Item::Show(row.uuid),
        };
        return Ok(Found {
            entries: vec![(Target::Item(item), None)],
            vouched,
        });
    }
    let entries = title
        .seasons
        .iter()
        .map(|number| {
            let season = seasons
                .iter()
                .find(|season| season.number == *number)
                .ok_or_else(|| format!("no season {number} of {:?} here", row.title))?;
            Ok((Target::Item(Item::Season(season.uuid)), title.episodes))
        })
        .collect::<Result<_, String>>()?;
    Ok(Found { entries, vouched })
}

/// The IDs, season numbers and names that a franchise asks about.
pub(super) struct Wanted {
    pub kinds: Vec<&'static str>,
    pub providers: Vec<&'static str>,
    pub values: Vec<String>,
    pub seasons: Vec<i32>,
    pub names: Vec<String>,
}

pub(super) fn wanted(franchise: &Franchise) -> Wanted {
    let titles = || franchise.orders.iter().flat_map(|order| &order.titles);
    let mut asked: Vec<_> = titles()
        .flat_map(|title| {
            let (stored, _) = kind(title.medium);
            ids(title)
                .into_iter()
                .map(move |(provider, id)| (stored, provider, id))
        })
        .collect();
    asked.sort();
    asked.dedup();
    let mut seasons: Vec<i32> = titles()
        .flat_map(|title| &title.seasons)
        .filter_map(|number| i32::try_from(*number).ok())
        .collect();
    seasons.sort();
    seasons.dedup();
    let mut all: Vec<String> = titles().flat_map(names).map(str::to_owned).collect();
    all.sort();
    all.dedup();
    Wanted {
        kinds: asked.iter().map(|a| a.0).collect(),
        providers: asked.iter().map(|a| a.1).collect(),
        values: asked.into_iter().map(|a| a.2).collect(),
        seasons,
        names: all,
    }
}

/// Resolve a franchise against what was read for [`wanted`].
pub(super) fn matched(
    franchise: &Franchise,
    rows: &[Row],
    folded: &HashMap<String, String>,
) -> Resolved {
    let rows: HashMap<_, _> = rows
        .iter()
        .map(|row| {
            let key = (row.kind.as_str(), row.provider.as_str(), row.value.as_str());
            (key, row)
        })
        .collect();
    let mut refused: Vec<Refusal> = Vec::new();
    let mut orders = Vec::new();
    let mut vouched: Vec<(String, String)> = Vec::new();
    for (order, position) in franchise.orders.iter().zip(1..) {
        let mut list = Vec::new();
        let mut at = 0;
        for title in &order.titles {
            match entries(title, &rows, folded) {
                Ok(found) => {
                    if let Some(ours) = found.vouched {
                        let pair = (title.title.clone(), ours);
                        if !vouched.contains(&pair) {
                            vouched.push(pair);
                        }
                    }
                    for (item, episodes) in found.entries {
                        at += 1;
                        list.push(Entry {
                            position: at,
                            item,
                            episodes: episodes.map(|range| (range.from, range.to)),
                        });
                    }
                }
                Err(reason) => {
                    at += u32::try_from(title.seasons.len().max(1)).unwrap_or(1);
                    let refusal = Refusal {
                        title: title.title.clone(),
                        reason,
                    };
                    if !refused.contains(&refusal) {
                        refused.push(refusal);
                    }
                }
            }
        }
        orders.push(ResolvedOrder {
            provider: order.provider,
            key: order.key.clone(),
            name: order.name.clone(),
            description: order.description.clone(),
            position,
            entries: list,
        });
    }
    Resolved {
        key: franchise.key.clone(),
        name: franchise.name.clone(),
        source: franchise.source.clone(),
        orders,
        refused,
        vouched,
    }
}

/// Find our items for the titles of a franchise. Reads only.
pub async fn resolve(pool: &PgPool, franchise: &Franchise) -> Result<Resolved> {
    let wanted = wanted(franchise);
    let rows: Vec<Row> = sqlx::query_as(ITEMS)
        .bind(&wanted.kinds)
        .bind(&wanted.providers)
        .bind(&wanted.values)
        .bind(&wanted.seasons)
        .fetch_all(pool)
        .await?;
    let folded: Vec<(String, String)> = sqlx::query_as(FOLD)
        .bind(&wanted.names)
        .fetch_all(pool)
        .await?;
    Ok(matched(franchise, &rows, &folded.into_iter().collect()))
}
