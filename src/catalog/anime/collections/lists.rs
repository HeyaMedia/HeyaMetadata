//! Anime Lists: which TMDB series, season or film each AniList and AniDB entry
//! is. The file is kept, and read again once a day.

use crate::{catalog::anime_sources, sources};
use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

/// One entry of the list, as far as TMDB goes.
pub(super) struct Entry {
    pub anilist: i64,
    /// `TV`, `MOVIE`, `OVA` and so on.
    pub kind: String,
    pub films: Vec<String>,
    pub show: Option<String>,
    pub season: Option<i32>,
    /// Episodes of the season that come before this entry.
    pub offset: Option<i32>,
}

#[derive(Default)]
pub(super) struct Lists {
    entries: Vec<Entry>,
    by_anilist: BTreeMap<i64, Vec<usize>>,
    by_season: BTreeMap<(String, i32), Vec<usize>>,
    anidb: BTreeMap<String, i64>,
}

impl Lists {
    pub fn of(&self, anilist: i64) -> impl Iterator<Item = &Entry> {
        self.by_anilist
            .get(&anilist)
            .into_iter()
            .flatten()
            .map(|&i| &self.entries[i])
    }
    pub fn of_season(&self, show: &str, season: i32) -> impl Iterator<Item = &Entry> {
        self.by_season
            .get(&(show.to_owned(), season))
            .into_iter()
            .flatten()
            .map(|&i| &self.entries[i])
    }
    pub fn anilist_of(&self, anidb: &str) -> Option<i64> {
        self.anidb.get(anidb).copied()
    }
    /// The TMDB IDs of every film that is listed.
    pub fn films(&self) -> BTreeSet<&str> {
        self.entries
            .iter()
            .flat_map(|e| e.films.iter().map(String::as_str))
            .collect()
    }
    /// The AniList entries of these films.
    pub fn of_films(&self, films: &BTreeSet<String>) -> impl Iterator<Item = i64> {
        self.entries
            .iter()
            .filter(|e| e.films.iter().any(|film| films.contains(film)))
            .map(|e| e.anilist)
    }
    /// The AniList entries of these series.
    pub fn of_shows(&self, shows: &BTreeSet<String>) -> impl Iterator<Item = i64> {
        self.entries
            .iter()
            .filter(|e| e.show.as_ref().is_some_and(|show| shows.contains(show)))
            .map(|e| e.anilist)
    }

    pub(super) fn parse(body: &[u8]) -> Result<Self> {
        let rows: Vec<Value> = serde_json::from_slice(body).context("invalid Anime Lists file")?;
        let number = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
        let mut lists = Self::default();
        for row in &rows {
            let Some(anilist) = row["anilist_id"].as_i64() else {
                continue;
            };
            if let Some(anidb) = row["anidb_id"].as_i64() {
                lists.anidb.entry(anidb.to_string()).or_insert(anilist);
            }
            let tmdb = &row["themoviedb_id"];
            let films = match &tmdb["movie"] {
                Value::Array(ids) => ids.iter().filter_map(Value::as_i64).collect(),
                id => id.as_i64().into_iter().collect::<Vec<_>>(),
            };
            let entry = Entry {
                anilist,
                kind: row["type"].as_str().unwrap_or_default().to_owned(),
                films: films.iter().map(ToString::to_string).collect(),
                show: tmdb["tv"].as_i64().map(|id| id.to_string()),
                season: number(&row["season"]["tmdb"]),
                offset: number(&row["episode_offset"]["tmdb"]),
            };
            let at = lists.entries.len();
            lists.by_anilist.entry(anilist).or_default().push(at);
            if let (Some(show), Some(season)) = (&entry.show, entry.season) {
                lists
                    .by_season
                    .entry((show.clone(), season))
                    .or_default()
                    .push(at);
            }
            lists.entries.push(entry);
        }
        Ok(lists)
    }
}

const SECTION: &str = "anime_collections";
const KEY: &str = "lists";

/// The kept file, or a newer one once a day. `None` before the first read.
pub(super) async fn read(pool: &PgPool) -> Result<Option<Lists>> {
    let row: Option<(i32, bool)> = sqlx::query_as(
        "SELECT id,coalesce(checked_at<now()-interval '23 hours',true) FROM sources
         WHERE provider='github' AND section=$1 AND key=$2",
    )
    .bind(SECTION)
    .bind(KEY)
    .fetch_optional(pool)
    .await?;
    let kept = match row {
        Some((id, _)) => sources::body(&mut *pool.acquire().await?, id).await?,
        None => None,
    };
    let due = row.is_none_or(|row| row.1);
    let fixtures = std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some();
    if due && !fixtures {
        match anime_sources::download(anime_sources::LISTS_URL).await {
            Ok(body) => {
                let lists = Lists::parse(&body)?;
                let mut tx = pool.begin().await?;
                let id = sources::request(&mut tx, None, "github", SECTION, KEY, "und").await?;
                sources::answer(&mut tx, id, &body).await?;
                sources::finish(&mut tx, id, sources::Finish::Ready).await?;
                tx.commit().await?;
                return Ok(Some(lists));
            }
            Err(error) => tracing::warn!("could not read Anime Lists: {error:#}"),
        }
    }
    kept.map(|body| Lists::parse(&body)).transpose()
}
