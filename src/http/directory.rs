//! Local-only reverse lookups for the catalogue.
use super::{
    ApiError,
    browse::{
        self,
        companies::{self, Company},
        genres::Scope,
    },
    shared,
};
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
    .api_route("/v1/studios",get_with(search,|op|shared::open("Catalog",op)
        .id("studioSearch").summary("Search studios and networks")
        .description("List credited TMDB studios and networks, optionally filtering by name. Each result includes its kind, numeric ID as a string and distinct title count. Use kind and value in the studio detail path.")
        .response::<200,Json<StudioSearch>>()))
    .api_route("/v1/studios/tmdb/{kind}/{id}",get_with(studio,|op|shared::open("Catalog",op)
        .id("studioTitles").summary("Browse a studio or network")
        .description("Use company or network and its TMDB ID. Published movies, series, anime and collections appear once each, newest first. Follow next as offset.")
        .response::<200,Json<StudioTitles>>()))
    .api_route("/v1/genres",get_with(genres,|op|shared::open("Catalog",op)
        .id("genres").summary("List genres and distinct title counts")
        .description("Case-insensitive genre groups, alphabetically by name. Defaults to screen titles. Use group=music for artists and album groups, whose counts are estimates. Follow next as offset.")
        .response::<200,Json<Genres>>()))
    .api_route("/v1/genres/titles",get_with(titles,|op|shared::open("Catalog",op)
        .id("genreTitles").summary("Browse titles in a genre")
        .description("Use a genre name and the same group as /v1/genres. Defaults to screen titles. Each saved title appears once, newest first. A music genre with very many titles lists its albums only. Read its UUID at /v1/catalog/{id}. Follow next as offset.")
        .response::<200,Json<GenreTitles>>()))
}

#[derive(Deserialize, JsonSchema)]
struct Page {
    /// Page size, 1–100. Defaults to 25.
    limit: Option<i64>,
    /// Zero-based offset, 0–10,000.
    offset: Option<i64>,
}
fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")
}
impl Page {
    fn bounds(&self) -> Result<(i64, i64), ApiError> {
        let (limit, offset) = (self.limit.unwrap_or(25), self.offset.unwrap_or_default());
        if !(1..=100).contains(&limit) || !(0..=10000).contains(&offset) {
            return Err(invalid());
        }
        Ok((limit, offset))
    }
}
fn next<T>(rows: &mut Vec<T>, limit: i64, offset: i64) -> Option<i64> {
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    (more && offset + limit <= 10000).then_some(offset + limit)
}
#[derive(Deserialize, JsonSchema)]
struct StudioQuery {
    /// At least two characters. Percent and underscore are literal.
    q: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}
#[derive(Deserialize, JsonSchema)]
struct StudioId {
    kind: String,
    id: String,
}
#[derive(Deserialize, JsonSchema)]
struct GenreQuery {
    /// Omit for screen titles. Filter by movies, tv, anime, collections or music.
    group: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}
#[derive(Deserialize, JsonSchema)]
struct GenreFilter {
    genre: String,
    group: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}
fn group(value: Option<&str>) -> Result<Vec<&'static str>, ApiError> {
    match value.unwrap_or("") {
        "" | "screen" => Ok(Scope::Screen.kinds()),
        "music" => Ok(Scope::Music.kinds()),
        name => Scope::Screen
            .sections()
            .iter()
            .find(|row| row.0 == name)
            .map(|row| vec![row.2])
            .ok_or_else(invalid),
    }
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct StudioSearch {
    items: Vec<Company>,
    next: Option<i64>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct StudioTitles {
    studio: Company,
    items: Vec<DirectoryTitle>,
    next: Option<i64>,
}
#[derive(Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
struct GenreCount {
    name: String,
    titles: i64,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Genres {
    items: Vec<GenreCount>,
    next: Option<i64>,
}
#[derive(Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
struct DirectoryTitle {
    id: Uuid,
    kind: String,
    title: String,
    date: Option<String>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct GenreTitles {
    items: Vec<DirectoryTitle>,
    next: Option<i64>,
}

/// The API names shows by whether they are anime, and albums release groups.
macro_rules! api_kind {
    () => {
        "CASE i.kind WHEN 'show' THEN CASE WHEN EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND s.anime)
             THEN 'anime' ELSE 'tv' END WHEN 'album' THEN 'release_group' ELSE i.kind::text END"
    };
}

/// The stored kinds of some API kinds, and which shows belong to them.
fn stored(kinds: &[&str]) -> (Vec<&'static str>, Vec<bool>) {
    let (mut items, mut anime) = (Vec::new(), Vec::new());
    for kind in kinds {
        items.push(match *kind {
            "movie" => "movie",
            "tv" | "anime" => "show",
            "collection" => "collection",
            "artist" => "artist",
            _ => "album",
        });
        if matches!(*kind, "tv" | "anime") {
            anime.push(*kind == "anime");
        }
    }
    (items, anime)
}

/// Distinct titles per genre of films and shows, by name. The items are few
/// beside those of music, so they lead to the genres and not the other way.
async fn screen_counts(
    pool: &PgPool,
    kinds: &[&str],
    limit: i64,
    offset: i64,
) -> sqlx::Result<Vec<GenreCount>> {
    let (items, anime) = stored(kinds);
    sqlx::query_as(
        "SELECT min(t.name) AS name,count(DISTINCT g.item_id) AS titles
         FROM (SELECT item_id FROM movies WHERE 'movie'=ANY($1)
               UNION ALL SELECT item_id FROM shows WHERE 'show'=ANY($1) AND anime=ANY($2)
               UNION ALL SELECT id FROM items WHERE 'collection'=ANY($1) AND kind='collection') k
         JOIN item_genres g ON g.item_id=k.item_id JOIN genres t ON t.id=g.genre_id
         WHERE t.type='genre'
         GROUP BY lower(t.name) ORDER BY lower(t.name) LIMIT $3 OFFSET $4",
    )
    .bind(items)
    .bind(anime)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// The genres of music, by name, from the list that the website keeps.
async fn music_counts(pool: &PgPool, limit: i64, offset: i64) -> anyhow::Result<Vec<GenreCount>> {
    let kept = browse::genres::cards(pool, Scope::Music).await?;
    let mut all: Vec<_> = kept.iter().collect();
    all.sort_by_cached_key(|genre| genre.name().to_lowercase());
    Ok(all
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(|genre| GenreCount {
            name: genre.name().to_owned(),
            titles: genre.titles(),
        })
        .collect())
}

/// A genre of music with more uses than this is read from the newest album on,
/// and one with fewer from its own items. Most uses are songs.
const COMMON: i64 = 50_000;

/// The newest albums and artists of a genre. One that is used very often lists
/// its albums only: they are more than any page reaches.
async fn music_titles(
    pool: &PgPool,
    genre: &str,
    limit: i64,
    offset: i64,
) -> sqlx::Result<Vec<DirectoryTitle>> {
    let (ids, common): (Vec<i32>, bool) = sqlx::query_as(
        "WITH named AS MATERIALIZED (
             SELECT id FROM genres WHERE type='genre' AND lower(name)=lower($1))
         SELECT ARRAY(SELECT id FROM named),
             (SELECT count(*) FROM (SELECT FROM item_genres
                 WHERE genre_id=ANY(ARRAY(SELECT id FROM named)) LIMIT $2) used)=$2",
    )
    .bind(genre)
    .bind(COMMON)
    .fetch_one(pool)
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = if common {
        "SELECT i.uuid AS id,'release_group' AS kind,i.title,i.date FROM items i
         WHERE i.kind='album' AND EXISTS(SELECT FROM item_genres g
             WHERE g.item_id=i.id AND g.genre_id=ANY($1))
         ORDER BY i.date DESC NULLS LAST,i.uuid LIMIT $2 OFFSET $3"
    } else {
        // Songs are left out before anything of an item is read.
        "SELECT i.uuid AS id,CASE i.kind WHEN 'album' THEN 'release_group' ELSE 'artist' END AS kind,
             i.title,i.date
         FROM (SELECT g.item_id FROM item_genres g JOIN albums k ON k.item_id=g.item_id
                   WHERE g.genre_id=ANY($1)
               UNION SELECT g.item_id FROM item_genres g JOIN artists k ON k.item_id=g.item_id
                   WHERE g.genre_id=ANY($1)) f
         JOIN items i ON i.id=f.item_id
         ORDER BY i.date DESC NULLS LAST,i.uuid LIMIT $2 OFFSET $3"
    };
    sqlx::query_as(sql)
        .bind(ids)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

async fn search(
    State(pool): State<PgPool>,
    Query(q): Query<StudioQuery>,
) -> Result<Json<StudioSearch>, ApiError> {
    let (limit, offset) = Page {
        limit: q.limit,
        offset: q.offset,
    }
    .bounds()?;
    let term = q.q.as_deref().unwrap_or("").trim();
    if (!term.is_empty() && term.chars().count() < 2) || term.len() > 256 || term.contains('\0') {
        return Err(invalid());
    }
    let mut items = companies::find_page(&pool, term, limit + 1, offset).await?;
    Ok(Json(StudioSearch {
        next: next(&mut items, limit, offset),
        items,
    }))
}

async fn studio(
    State(pool): State<PgPool>,
    Path(id): Path<StudioId>,
    Query(page): Query<Page>,
) -> Result<Json<StudioTitles>, ApiError> {
    let (limit, offset) = page.bounds()?;
    if !companies::valid(&id.kind, &id.id) || !crate::catalog::lookup::positive(&id.id) {
        return Err(invalid());
    }
    // TMDB numbers its networks and its companies separately.
    let scheme = if id.kind == "network" {
        "tmdb_network"
    } else {
        "tmdb"
    };
    let role = companies::relation(&id.kind);
    let (name, titles): (String, i64) = sqlx::query_as(
        "SELECT i.title,count(DISTINCT c.item_id) FROM external_ids x
         JOIN items i ON i.id=x.item_id
         JOIN item_companies c ON c.company_id=x.item_id AND c.role=$3
         JOIN items t ON t.id=c.item_id AND t.kind IN ('movie','show','collection')
         WHERE x.kind='company' AND x.provider=$1 AND x.value=$2 GROUP BY i.title",
    )
    .bind(scheme)
    .bind(&id.id)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .map_err(ApiError::unavailable)?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    let mut items: Vec<DirectoryTitle> = sqlx::query_as(concat!(
        "SELECT i.uuid AS id,",
        api_kind!(),
        " AS kind,i.title,i.date FROM items i
         WHERE i.id IN (SELECT c.item_id FROM external_ids x
             JOIN item_companies c ON c.company_id=x.item_id AND c.role=$3
             WHERE x.kind='company' AND x.provider=$1 AND x.value=$2)
           AND i.kind IN ('movie','show','collection')
         ORDER BY i.date DESC NULLS LAST,lower(i.title),i.id LIMIT $4 OFFSET $5"
    ))
    .bind(scheme)
    .bind(&id.id)
    .bind(role)
    .bind(limit + 1)
    .bind(offset)
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(Json(StudioTitles {
        studio: Company {
            name,
            kind: id.kind,
            value: id.id,
            titles,
        },
        next: next(&mut items, limit, offset),
        items,
    }))
}

async fn genres(
    State(pool): State<PgPool>,
    Query(q): Query<GenreQuery>,
) -> Result<Json<Genres>, ApiError> {
    let (limit, offset) = Page {
        limit: q.limit,
        offset: q.offset,
    }
    .bounds()?;
    let kinds = group(q.group.as_deref())?;
    let mut items = if q.group.as_deref() == Some("music") {
        music_counts(&pool, limit + 1, offset)
            .await
            .map_err(ApiError::unavailable)?
    } else {
        screen_counts(&pool, &kinds, limit + 1, offset)
            .await
            .map_err(ApiError::unavailable)?
    };
    Ok(Json(Genres {
        next: next(&mut items, limit, offset),
        items,
    }))
}
async fn titles(
    State(pool): State<PgPool>,
    Query(f): Query<GenreFilter>,
) -> Result<Json<GenreTitles>, ApiError> {
    let (limit, offset) = Page {
        limit: f.limit,
        offset: f.offset,
    }
    .bounds()?;
    let genre = f.genre.trim();
    if genre.is_empty() || genre.len() > 256 || genre.contains('\0') {
        return Err(invalid());
    }
    let kinds = group(f.group.as_deref())?;
    if f.group.as_deref() == Some("music") {
        let mut items = music_titles(&pool, genre, limit + 1, offset)
            .await
            .map_err(ApiError::unavailable)?;
        return Ok(Json(GenreTitles {
            next: next(&mut items, limit, offset),
            items,
        }));
    }
    let (stored_kinds, anime) = stored(&kinds);
    let mut items: Vec<DirectoryTitle> = sqlx::query_as(concat!(
        "SELECT i.uuid AS id,",
        api_kind!(),
        " AS kind,i.title,i.date FROM items i
         WHERE i.id IN (SELECT g.item_id FROM genres t JOIN item_genres g ON g.genre_id=t.id
             WHERE t.type='genre' AND lower(t.name)=lower($3))
           AND i.kind=ANY($1::item_kind[])
           AND (i.kind<>'show' OR EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND s.anime=ANY($2)))
         ORDER BY i.date DESC NULLS LAST,lower(i.title),i.id LIMIT $4 OFFSET $5"
    ))
    .bind(stored_kinds)
    .bind(anime)
    .bind(genre)
    .bind(limit + 1)
    .bind(offset)
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(Json(GenreTitles {
        next: next(&mut items, limit, offset),
        items,
    }))
}
