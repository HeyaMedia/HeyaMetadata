//! The card of a film, a series, a season or an episode.
use super::{
    read::{Name, Shape, Shared, year},
    *,
};
use crate::http::browse::images;

#[derive(sqlx::FromRow)]
struct Title {
    title: String,
    date: Option<String>,
    minutes: Option<i32>,
    seasons: Option<i32>,
    episodes: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    series: Option<String>,
    series_id: Option<Uuid>,
    season_id: Option<Uuid>,
    about: Option<String>,
    adult: bool,
    /// Itself, then its season and its series.
    family: Vec<i32>,
}

async fn title(pool: &PgPool, item: i32) -> Result<Option<Title>, ApiError> {
    sqlx::query_as(
        "SELECT i.title,i.date,coalesce(m.runtime_minutes,e.runtime_minutes,
             CASE WHEN i.kind='show' THEN sh.runtime_minutes END) AS minutes,
           -- Neither specials nor an announcement is a season.
           coalesce((SELECT nullif(count(*),0)::int FROM seasons n WHERE n.show_id=i.id AND n.number>0 AND n.episode_count>0),
             sh.season_count) AS seasons,s.episode_count AS episodes,
           coalesce(s.number,es.number) AS season,e.number AS episode,series.title AS series,
           series.uuid AS series_id,(SELECT uuid FROM items WHERE id=e.season_id) AS season_id,
           d.text AS about,coalesce(m.adult,false) AS adult,
           array_remove(ARRAY[i.id,e.season_id,series.id],NULL) AS family
         FROM items i
         LEFT JOIN movies m ON m.item_id=i.id
         LEFT JOIN shows sh ON sh.item_id=i.id
         LEFT JOIN seasons s ON s.item_id=i.id
         LEFT JOIN episodes e ON e.item_id=i.id
         LEFT JOIN seasons es ON es.item_id=e.season_id
         LEFT JOIN items series ON series.id=coalesce(s.show_id,es.show_id)
         LEFT JOIN descriptions d ON d.id=i.overview_id
         WHERE i.id=$1",
    )
    .bind(item)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)
}

/// The best picture of these kinds, of the first of the items that has one.
async fn art(
    pool: &PgPool,
    items: &[i32],
    kinds: &[&str],
    width: &str,
) -> Result<Option<String>, ApiError> {
    let found: Vec<(String, String)> = sqlx::query_as(
        "SELECT w.provider,w.url FROM artwork w JOIN items i ON i.id=w.item_id
         LEFT JOIN terms l ON l.id=w.language_id
         WHERE w.item_id=ANY($1) AND w.type=ANY($2)
         ORDER BY array_position($1,w.item_id),w.id IS NOT DISTINCT FROM i.image_id DESC,
           w.provider='tmdb' DESC,coalesce(split_part(l.code,'-',1) IN ('en','und','xx'),true) DESC,
           w.position,w.id LIMIT 8",
    )
    .bind(items)
    .bind(kinds)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(found.iter().find_map(|(provider, url)| {
        if provider == "tmdb" {
            images::tmdb(url, width)
        } else {
            images::preview(url)
        }
    }))
}

const POSTER: &[&str] = &["poster", "movieposter", "tvposter", "seasonposter", "cover"];
const STILL: &[&str] = &["still"];
const BEHIND: &[&str] = &[
    "backdrop",
    "moviebackground",
    "movie4kbackground",
    "showbackground",
];

pub(super) async fn gather(
    pool: &PgPool,
    found: &catalog::lookup::Item,
    region: &str,
    whole: bool,
) -> Result<Option<Shared>, ApiError> {
    let Some(t) = title(pool, found.id).await?.filter(|t| !t.adult) else {
        return Ok(None);
    };
    let episode = found.kind == "episode";
    let behind = art(pool, &t.family, BEHIND, "w1280");
    let (cover, shape, backdrop) = if episode {
        let (still, behind) = tokio::try_join!(art(pool, &t.family[..1], STILL, "w780"), behind)?;
        let own = still.is_some();
        (
            still.or_else(|| behind.clone()),
            Shape::Wide,
            behind.filter(|_| !own),
        )
    } else {
        let (poster, behind) = tokio::try_join!(art(pool, &t.family, POSTER, "w500"), behind)?;
        (poster, Shape::Poster, behind)
    };
    let (mut offers, mut trailer, mut markets) = (Vec::new(), None, Vec::new());
    if whole {
        (offers, trailer, markets) = tokio::try_join!(
            availability::watch(pool, found.uuid, region),
            availability::trailer(pool, found.uuid),
            availability::markets(pool, found.uuid),
        )?;
        offers.truncate(8);
    }
    let count = |n: Option<i32>, what: &str| {
        let n = n.filter(|n| *n > 0)?;
        Some(format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
    };
    let minutes = t
        .minutes
        .filter(|m| *m > 0)
        .map(|m| match (m / 60, m % 60) {
            (0, m) => format!("{m} min"),
            (h, 0) => format!("{h} h"),
            (h, m) => format!("{h} h {m} min"),
        });
    let series = t.series.unwrap_or_default();
    let (kind, by) = match found.kind.as_str() {
        "movie" => ("film", String::new()),
        "show" => ("series", String::new()),
        "season" => ("season", series),
        _ => match (t.season, t.episode) {
            (Some(s), Some(e)) => ("episode", format!("{series} · S{s:02}E{e:02}")),
            _ => ("episode", series),
        },
    };
    let name = |name: String, join: &str, id| Name {
        name,
        join: join.to_owned(),
        id,
    };
    let names = match (kind, by.rsplit_once(" · ")) {
        ("episode", Some((series, place))) => vec![
            name(series.to_owned(), " · ", t.series_id),
            name(place.to_owned(), "", t.season_id),
        ],
        ("season" | "episode", _) => vec![name(by.clone(), "", t.series_id)],
        _ => Vec::new(),
    };
    let facts = match kind {
        "series" => vec![year(t.date), count(t.seasons, "season")],
        "season" => vec![year(t.date), count(t.episodes, "episode")],
        _ => vec![year(t.date), minutes],
    };
    Ok(Some(Shared {
        id: found.uuid,
        kind,
        title: t.title,
        by,
        facts: facts.into_iter().flatten().collect(),
        cover,
        shape,
        backdrop,
        about: t.about.filter(|text| !text.trim().is_empty()),
        offers,
        listen: Vec::new(),
        video: trailer.map(|(id, _)| id),
        find: None,
        region: region.to_owned(),
        markets,
        names,
        album: None,
        ask: None,
        more: Vec::new(),
    }))
}
