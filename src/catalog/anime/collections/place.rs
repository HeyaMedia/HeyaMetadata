//! Which of our series, seasons, episodes or films an AniList entry is. When
//! it is not certain, there is no answer.

use super::{
    lists::{Entry, Lists},
    media::Media,
};
use crate::catalog::viewing_orders::NotRead;
use anyhow::Result;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Season {
    item: i32,
    /// Number and air date of each episode we hold.
    episodes: BTreeMap<i32, Option<String>>,
}

struct Show {
    id: i32,
    title: String,
    seasons: BTreeMap<i32, Season>,
}

#[derive(Clone)]
struct Film {
    id: i32,
    title: String,
    date: Option<String>,
    tmdb: String,
}

pub(super) struct Catalogue {
    shows: BTreeMap<String, Show>,
    films: BTreeMap<String, Film>,
    /// Films by folded title.
    named: BTreeMap<String, Vec<Film>>,
    /// The season that carries an AniList ID, as show and number.
    seasonal: BTreeMap<i64, (String, i32)>,
}

/// An entry as one of our items.
#[derive(Clone)]
pub(super) struct Placed {
    /// The series or the film.
    pub title: i32,
    pub name: String,
    /// What the order lists: the season or the film.
    pub item: i32,
    /// The season of a series; films have none.
    pub season: Option<i32>,
    pub episodes: Option<(i32, i32)>,
}

pub(super) enum Place {
    At(Placed),
    No(String),
    /// A film that is only mentioned so far.
    Unread(NotRead),
}

fn no(why: impl Into<String>) -> Place {
    Place::No(why.into())
}

fn days(date: &str) -> Option<i64> {
    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    Some(year * 365 + year / 4 + (month - 1) * 3057 / 100 + day)
}

/// The names of an entry to look for a film under.
fn names(media: &Media) -> Vec<&str> {
    let title = &media.title;
    [&title.english, &title.romaji, &title.native]
        .into_iter()
        .flatten()
        .chain(&media.synonyms)
        .map(String::as_str)
        .collect()
}

fn fold(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Catalogue {
    pub async fn read(pool: &PgPool, media: &BTreeMap<i64, Media>, lists: &Lists) -> Result<Self> {
        let entries: Vec<&Entry> = media.keys().flat_map(|&id| lists.of(id)).collect();
        let mut tv: BTreeSet<&str> = entries.iter().filter_map(|e| e.show.as_deref()).collect();
        let seasonal: Vec<(String, String, i32)> = sqlx::query_as(
            "SELECT e.value,x.value,s.number FROM external_ids e
             JOIN seasons s ON s.item_id=e.item_id
             JOIN external_ids x ON x.item_id=s.show_id AND x.kind='show' AND x.provider='tmdb'
             WHERE e.kind='season' AND e.provider='anilist' AND e.value=ANY($1)",
        )
        .bind(media.keys().map(ToString::to_string).collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
        tv.extend(seasonal.iter().map(|row| row.1.as_str()));
        let rows: Vec<(String, i32, String, i32, i32, Option<i32>, Option<String>)> =
            sqlx::query_as(
                "SELECT x.value,i.id,i.title,s.number,s.item_id,e.number,o.date
                 FROM external_ids x JOIN items i ON i.id=x.item_id
                 JOIN seasons s ON s.show_id=i.id
                 LEFT JOIN episodes e ON e.season_id=s.item_id
                 LEFT JOIN items o ON o.id=e.item_id
                 WHERE x.kind='show' AND x.provider='tmdb' AND x.value=ANY($1)",
            )
            .bind(tv.iter().copied().collect::<Vec<_>>())
            .fetch_all(pool)
            .await?;
        let mut shows = BTreeMap::new();
        for (tmdb, id, title, number, item, episode, date) in rows {
            let show = shows.entry(tmdb).or_insert_with(|| Show {
                id,
                title,
                seasons: BTreeMap::new(),
            });
            let season: &mut Season = show.seasons.entry(number).or_default();
            season.item = item;
            if let Some(episode) = episode {
                season.episodes.insert(episode, date);
            }
        }
        let wanted: Vec<&str> = entries
            .iter()
            .flat_map(|e| e.films.iter().map(String::as_str))
            .collect();
        let rows: Vec<(String, i32, String, Option<String>)> = sqlx::query_as(
            "SELECT x.value,i.id,i.title,i.date FROM external_ids x JOIN items i ON i.id=x.item_id
             WHERE x.kind='movie' AND x.provider='tmdb' AND x.value=ANY($1)",
        )
        .bind(wanted)
        .fetch_all(pool)
        .await?;
        let films = rows
            .into_iter()
            .map(|(tmdb, id, title, date)| {
                let film = Film {
                    id,
                    title,
                    date,
                    tmdb: tmdb.clone(),
                };
                (tmdb, film)
            })
            .collect();
        let wanted: Vec<&str> = media.values().flat_map(names).collect();
        let rows: Vec<(String, i32, String, Option<String>, String)> = sqlx::query_as(
            "WITH want AS (SELECT DISTINCT fold(n) AS name FROM unnest($1::text[]) n),
             hits AS (
               SELECT w.name,i.id FROM want w
                 JOIN items i ON i.kind='movie' AND fold(i.title)=w.name
               UNION
               SELECT w.name,i.id FROM want w JOIN titles t ON fold(t.title)=w.name
                 JOIN items i ON i.id=t.item_id AND i.kind='movie'
             )
             SELECT h.name,i.id,i.title,i.date,x.value FROM hits h JOIN items i ON i.id=h.id
             JOIN external_ids x ON x.item_id=i.id AND x.kind='movie' AND x.provider='tmdb'",
        )
        .bind(wanted)
        .fetch_all(pool)
        .await?;
        let mut named = BTreeMap::<String, Vec<Film>>::new();
        for (name, id, title, date, tmdb) in rows {
            named.entry(fold(&name)).or_default().push(Film {
                id,
                title,
                date,
                tmdb,
            });
        }
        Ok(Self {
            shows,
            films,
            named,
            seasonal: seasonal
                .into_iter()
                .filter_map(|(id, show, number)| Some((id.parse().ok()?, (show, number))))
                .collect(),
        })
    }

    pub fn place(&self, media: &Media, lists: &Lists) -> Place {
        if media.status.as_deref() == Some("NOT_YET_RELEASED") {
            return no("not released yet");
        }
        let listed = lists.of(media.id).any(|e| !e.films.is_empty());
        if media.is("MOVIE") || (listed && !media.is("TV")) {
            match self.film(media, lists) {
                Ok(Some(place)) => return place,
                Ok(None) => {}
                Err(why) => return no(why),
            }
        }
        let why = match self.listed(media, lists) {
            Ok(place) => return Place::At(place),
            Err(why) => why,
        };
        self.aired(media, lists).map_or_else(|| no(why), Place::At)
    }

    /// The film of an entry: the one Anime Lists names, else the one with the
    /// same title and release day.
    fn film(&self, media: &Media, lists: &Lists) -> Result<Option<Place>, &'static str> {
        let mut found: BTreeMap<i32, &Film> = lists
            .of(media.id)
            .flat_map(|e| &e.films)
            .filter_map(|tmdb| self.films.get(tmdb))
            .map(|film| (film.id, film))
            .collect();
        if found.is_empty() {
            let day = media.start.day();
            let year = media.start.year.map(|y| format!("{y:04}"));
            let same: BTreeMap<i32, &Film> = names(media)
                .into_iter()
                .flat_map(|name| self.named.get(&fold(name)).into_iter().flatten())
                .filter(|film| {
                    film.date.as_deref().and_then(|d| d.get(..4)) == year.as_deref()
                        || film.date.is_none()
                })
                .map(|film| (film.id, film))
                .collect();
            found = same
                .iter()
                .filter(|(_, film)| day.is_some() && film.date == day)
                .map(|(&id, &film)| (id, film))
                .collect();
            // By the year only when one side has no day.
            if found.is_empty() {
                found = same
                    .into_iter()
                    .filter(|(_, film)| {
                        day.is_none() || film.date.as_ref().is_none_or(|d| d.len() < 10)
                    })
                    .collect();
            }
        }
        if found.len() > 1 {
            return Err("several films could be it");
        }
        Ok(found.into_values().next().map(|film| {
            if film.date.is_none() {
                return Place::Unread(NotRead {
                    kind: "movie",
                    ids: vec![("tmdb", film.tmdb.clone())],
                    season: None,
                });
            }
            Place::At(Placed {
                title: film.id,
                name: film.title.clone(),
                item: film.id,
                season: None,
                episodes: None,
            })
        }))
    }

    /// Where Anime Lists puts the entry, when what we hold agrees.
    fn listed(&self, media: &Media, lists: &Lists) -> Result<Placed, String> {
        let entry = lists.of(media.id).find(|e| e.show.is_some());
        let Some(entry) = entry else {
            let Some((show, number)) = self.seasonal.get(&media.id) else {
                return Err("no TMDB mapping".into());
            };
            let show = self.shows.get(show).ok_or("its series is not held")?;
            let season = show.seasons.get(number).ok_or("no such season")?;
            let first = season.episodes.keys().next().copied().unwrap_or(1);
            let last = season.episodes.keys().next_back().copied().unwrap_or(0);
            return show.range(*number, first, last, media);
        };
        let tmdb = entry.show.as_deref().unwrap_or_default();
        let show = self
            .shows
            .get(tmdb)
            .ok_or("its series is not in the catalogue")?;
        let number = entry.season.ok_or("Anime Lists gives no season")?;
        let title = &show.title;
        let season = show
            .seasons
            .get(&number)
            .ok_or_else(|| format!("{title} has no season {number}"))?;
        let held = season.episodes.keys().next_back().copied();
        let held = held.ok_or_else(|| format!("{title}: season {number} has no episodes"))?;
        let others = || {
            lists
                .of_season(tmdb, number)
                .filter(|e| e.anilist != media.id && e.kind != "MOVIE")
        };
        let count = media.episodes;
        let (first, last) = if let Some(offset) = entry.offset {
            let count = count.ok_or("an offset without an episode count")?;
            (offset + 1, offset + count)
        } else if number == 0 {
            return Err(format!("{title}: a special without a place in season 0"));
        } else if others().any(|e| e.offset.is_some()) {
            (1, count.ok_or("a split season without an episode count")?)
        } else if others().next().is_some() {
            return Err(format!(
                "{title}: season {number} is shared with other entries"
            ));
        } else {
            (1, held)
        };
        show.range(number, first, last, media)
    }

    /// An unbroken run of regular episodes whose first day, last day and number
    /// are those of the entry.
    fn aired(&self, media: &Media, lists: &Lists) -> Option<Placed> {
        let (start, end, count) = (media.start.day()?, media.end.day()?, media.episodes?);
        let tmdb = lists.of(media.id).find_map(|e| e.show.as_deref())?;
        let show = self.shows.get(tmdb)?;
        let mut runs = Vec::new();
        for (&number, season) in show.seasons.iter().filter(|(n, _)| **n > 0) {
            for (&first, date) in &season.episodes {
                let last = first + count - 1;
                if count > 0
                    && date.as_ref() == Some(&start)
                    && season.episodes.get(&last).and_then(Option::as_ref) == Some(&end)
                    && season.episodes.range(first..=last).count() == count as usize
                {
                    runs.push((number, first, last));
                }
            }
        }
        match runs[..] {
            [(number, first, last)] => Some(show.placed(number, first, last)),
            _ => None,
        }
    }
}

impl Show {
    /// Episodes of a season, checked against when the entry began.
    fn range(&self, number: i32, first: i32, last: i32, media: &Media) -> Result<Placed, String> {
        let title = &self.title;
        let season = self.seasons.get(&number).ok_or("no such season")?;
        let held = season.episodes.keys().next_back().copied().unwrap_or(0);
        if held == 0 {
            return Err(format!("{title}: season {number} has no episodes"));
        }
        if last > held && media.status.as_deref() == Some("FINISHED") {
            return Err(format!("{title}: episodes {first}-{last} of {held} held"));
        }
        let start = media.start.day().ok_or("AniList has no first day")?;
        let ours = season
            .episodes
            .get(&first)
            .and_then(Option::as_ref)
            .ok_or_else(|| format!("{title}: no air date for its first episode"))?;
        if days(&start)
            .zip(days(ours))
            .is_none_or(|(a, b)| (a - b).abs() > 45)
        {
            return Err(format!(
                "{title}: season {number} episode {first} aired {ours}, the entry began {start}"
            ));
        }
        Ok(self.placed(number, first, last))
    }

    fn placed(&self, number: i32, first: i32, last: i32) -> Placed {
        let season = &self.seasons[&number];
        let held = season.episodes.keys().next_back().copied().unwrap_or(0);
        // A whole season has no range.
        let part = first > 1 || last < held || number == 0;
        Placed {
            title: self.id,
            name: self.title.clone(),
            item: season.item,
            season: Some(number),
            episodes: part.then_some((first, last)),
        }
    }
}
