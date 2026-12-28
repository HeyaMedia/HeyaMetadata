//! Anime collections: everything that sequels and prequels connect, with its
//! side stories, in release order and, where it differs, story order.

mod chain;
mod lists;
mod media;
mod place;
mod records;

use crate::{
    catalog::viewing_orders::{self, NotRead, Written},
    items,
};
use anyhow::Result;
use chain::Chains;
use lists::Lists;
use media::Media;
use place::{Catalogue, Place, Placed};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{LazyLock, Mutex},
};

/// Who the orders are from. The relations are mostly AniList's.
const PROVIDER: &str = "anilist";

/// What has been logged since the start.
static LOGGED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn once(message: String) {
    if LOGGED.lock().expect("logged").insert(message.clone()) {
        tracing::info!("anime collections: {message}");
    }
}

struct Collection {
    key: String,
    name: String,
    release: Vec<Placed>,
    story: Option<Vec<Placed>>,
}

/// The series of the catalogue that are anime, by TMDB ID, and the AniList IDs
/// their seasons carry.
async fn seeds(pool: &PgPool, lists: &Lists) -> Result<BTreeSet<i64>> {
    let shows: Vec<String> = sqlx::query_scalar(
        "SELECT x.value FROM shows s
         JOIN external_ids x ON x.item_id=s.item_id AND x.kind='show' AND x.provider='tmdb'
         WHERE s.anime AND EXISTS (SELECT FROM seasons n JOIN episodes e ON e.season_id=n.item_id
           WHERE n.show_id=s.item_id)",
    )
    .fetch_all(pool)
    .await?;
    let seasons: Vec<String> = sqlx::query_scalar(
        "SELECT e.value FROM external_ids e WHERE e.kind='season' AND e.provider='anilist'",
    )
    .fetch_all(pool)
    .await?;
    // Anime Lists has anime only, so a listed film needs no further mark.
    let films: Vec<String> = sqlx::query_scalar(
        "SELECT x.value FROM external_ids x
         WHERE x.kind='movie' AND x.provider='tmdb' AND x.value=ANY($1)",
    )
    .bind(lists.films().into_iter().collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    let mut seeds: BTreeSet<i64> = lists.of_shows(&shows.into_iter().collect()).collect();
    seeds.extend(lists.of_films(&films.into_iter().collect()));
    seeds.extend(seasons.iter().filter_map(|id| id.parse::<i64>().ok()));
    Ok(seeds)
}

/// The series an entry is a side story of.
fn parents(media: &BTreeMap<i64, Media>, id: i64) -> BTreeSet<i64> {
    let mut found: BTreeSet<i64> = media
        .get(&id)
        .into_iter()
        .flat_map(Media::anime)
        .filter(|e| e.relation == "PARENT")
        .map(|e| e.node.id)
        .collect();
    found.extend(
        media
            .values()
            .filter(|m| {
                m.anime()
                    .any(|e| e.relation == "SIDE_STORY" && e.node.id == id)
            })
            .map(|m| m.id),
    );
    found
}

struct Build<'a> {
    media: &'a BTreeMap<i64, Media>,
    lists: &'a Lists,
    catalogue: &'a Catalogue,
    chains: Chains,
    unread: BTreeSet<(&'static str, Vec<(&'static str, String)>)>,
}

impl Build<'_> {
    fn place(&mut self, id: i64) -> Option<Placed> {
        let media = &self.media[&id];
        match self.catalogue.place(media, self.lists) {
            Place::At(placed) => Some(placed),
            Place::No(why) => {
                once(format!("left out {}: {why}", media.name()));
                None
            }
            Place::Unread(title) => {
                once(format!(
                    "left out {}: its film is not read yet",
                    media.name()
                ));
                self.unread.insert((title.kind, title.ids));
                None
            }
        }
    }

    fn collection(&mut self, group: &BTreeSet<i64>, chained: &BTreeSet<i64>) -> Option<Collection> {
        let mut placed = BTreeMap::new();
        for &id in group {
            if self.chains.recaps.contains(&id) {
                once(format!("left out {}: a recap", self.media[&id].name()));
            } else if let Some(at) = self.place(id) {
                placed.insert(id, at);
            }
        }
        // A side story needs its parent here, and AniDB or the series to agree.
        let mut sides = BTreeMap::new();
        for (&parent, at) in &placed {
            let media = &self.media[&parent];
            let mut near: BTreeSet<i64> = media
                .anime()
                .filter(|e| e.relation == "SIDE_STORY")
                .map(|e| e.node.id)
                .collect();
            near.extend(
                self.media
                    .values()
                    .filter(|m| {
                        m.anime()
                            .any(|e| e.relation == "PARENT" && e.node.id == parent)
                    })
                    .map(|m| m.id),
            );
            for id in near {
                if chained.contains(&id)
                    || group.contains(&id)
                    || !self.media.contains_key(&id)
                    || self.chains.recaps.contains(&id)
                {
                    continue;
                }
                let Place::At(side) = self.catalogue.place(&self.media[&id], self.lists) else {
                    continue;
                };
                if self.chains.sides.contains(&(parent, id)) || side.title == at.title {
                    sides.insert(id, side);
                } else {
                    once(format!(
                        "left out {}: not known to be a side story of {}",
                        self.media[&id].name(),
                        media.name()
                    ));
                }
            }
        }
        let mut entries: Vec<(i64, Placed)> = placed
            .iter()
            .chain(&sides)
            .map(|(&id, at)| (id, at.clone()))
            .collect();
        entries.sort_by_key(|(id, _)| (self.media[id].start.order(), *id));
        let mut listed = BTreeSet::new();
        entries.retain(|(_, at)| listed.insert((at.item, at.episodes)));
        let titles: BTreeSet<i32> = entries.iter().map(|(_, at)| at.title).collect();
        if titles.len() < 2 {
            return None;
        }
        let name = entries[0].1.name.clone();

        // The first series of the chain, or the series these films belong to.
        let tv = |id: &&i64| self.media.get(*id).is_some_and(|m| m.is("TV"));
        let date = |id: &&i64| (self.media[*id].start.order(), **id);
        let first = group.iter().filter(tv).min_by_key(date).copied();
        let first = first.or_else(|| {
            let above: BTreeSet<i64> = group
                .iter()
                .flat_map(|&id| parents(self.media, id))
                .collect();
            above.iter().filter(tv).min_by_key(date).copied()
        });
        if let Some(first) = first
            && self.place(first).is_none()
        {
            once(format!(
                "held back {name}: its first series cannot be placed"
            ));
            return None;
        }
        // A season missing between two that are here.
        let seasons: Vec<(i32, i32)> = entries
            .iter()
            .filter_map(|(_, at)| Some((at.title, at.season.filter(|n| *n > 0)?)))
            .collect();
        for &id in group {
            if placed.contains_key(&id) || self.chains.recaps.contains(&id) {
                continue;
            }
            let missing = self.media[&id].is("TV")
                && self.lists.of(id).any(|entry| {
                    let Some(number) = entry.season.filter(|n| *n > 0) else {
                        return false;
                    };
                    entries.iter().any(|(other, at)| {
                        self.lists.of(*other).any(|e| e.show == entry.show)
                            && seasons.iter().any(|&(t, n)| t == at.title && n < number)
                            && seasons.iter().any(|&(t, n)| t == at.title && n > number)
                    })
                });
            if missing {
                once(format!(
                    "held back {name}: {} is missing between its seasons",
                    self.media[&id].name()
                ));
                return None;
            }
        }
        let release: Vec<i64> = entries
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| placed.contains_key(id))
            .collect();
        let story = self.chains.story(self.media, &release);
        let at: BTreeMap<i64, Placed> = entries.iter().cloned().collect();
        Some(Collection {
            key: format!("anime-{}", group.first()?),
            name,
            story: (story != release).then(|| story.iter().map(|id| at[id].clone()).collect()),
            release: entries.into_iter().map(|(_, at)| at).collect(),
        })
    }
}

fn order<'a>(name: &'a str, position: i32, entries: &[Placed]) -> Result<Written<'a>> {
    let mut rows = Vec::with_capacity(entries.len());
    for (index, at) in entries.iter().enumerate() {
        rows.push((
            i32::try_from(index + 1)?,
            at.item,
            at.episodes.map(|e| e.0),
            at.episodes.map(|e| e.1),
        ));
    }
    Ok(Written {
        name,
        position,
        description: None,
        provider: PROVIDER,
        rows,
    })
}

/// Read what is new, and bring the collections up to it. Returns how many
/// collections changed.
pub(crate) async fn sync(pool: &PgPool) -> Result<i64> {
    let Some(lists) = lists::read(pool).await? else {
        return Ok(0);
    };
    let seeds = seeds(pool, &lists).await?;
    let (media, complete) = media::read(pool, &seeds).await?;
    let related = media::relate(pool, &media).await? + records::link(pool, &lists).await?;
    if !complete {
        // Short chains would give wrong collections.
        tracing::info!(related, "anime collections wait for the rest of AniList");
        return Ok(0);
    }
    let claims = chain::anidb(pool, &lists).await?;
    let chains = chain::chains(&media, &claims);
    for line in &chains.disagreements {
        once(line.clone());
    }
    let groups = chains.groups(&media);
    let chained: BTreeSet<i64> = groups
        .iter()
        .filter(|group| group.len() > 1)
        .flatten()
        .copied()
        .collect();
    let catalogue = Catalogue::read(pool, &media, &lists).await?;
    let mut build = Build {
        media: &media,
        lists: &lists,
        catalogue: &catalogue,
        chains,
        unread: BTreeSet::new(),
    };
    // Titles that an order of ours or of the packs holds are theirs.
    let covered: BTreeSet<i32> = sqlx::query_scalar(
        "SELECT DISTINCT coalesce(s.show_id,e.item_id) FROM viewing_orders o
         JOIN viewing_order_items e ON e.order_id=o.id
         LEFT JOIN seasons s ON s.item_id=e.item_id
         WHERE o.provider<>$1",
    )
    .bind(PROVIDER)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut changed = 0;
    let mut written = Vec::new();
    for group in &groups {
        let Some(found) = build.collection(group, &chained) else {
            continue;
        };
        if found.release.iter().any(|at| covered.contains(&at.title)) {
            once(format!("{} has another viewing order", found.name));
            continue;
        }
        let mut orders = vec![order("Release order", 0, &found.release)?];
        if let Some(story) = &found.story {
            orders.push(order("Story order", 1, story)?);
        }
        let (collection, wrote) =
            viewing_orders::write(pool, &found.key, &found.name, &orders, |p| p == PROVIDER)
                .await?;
        written.push(collection);
        changed += i64::from(wrote);
    }
    // Those that no longer hold together lose their orders.
    let mut tx = pool.begin().await?;
    let gone: Vec<i32> = sqlx::query_scalar(
        "DELETE FROM viewing_orders WHERE provider=$1 AND NOT collection_id=ANY($2)
         RETURNING collection_id",
    )
    .bind(PROVIDER)
    .bind(&written)
    .fetch_all(&mut *tx)
    .await?;
    let gone: BTreeSet<i32> = gone.into_iter().collect();
    if !gone.is_empty() {
        changed += i64::try_from(gone.len())?;
        items::changed_many(&mut tx, &gone.into_iter().collect::<Vec<_>>()).await?;
    }
    tx.commit().await?;
    for (kind, ids) in std::mem::take(&mut build.unread) {
        viewing_orders::ask(
            pool,
            &NotRead {
                kind,
                ids,
                season: None,
            },
        )
        .await?;
    }
    tracing::info!(
        collections = written.len(),
        changed,
        related,
        "anime collections"
    );
    Ok(changed)
}
