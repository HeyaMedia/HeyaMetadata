//! Authenticated, local-only reverse lookups for the catalogue.
use super::{
    ApiError,
    browse::{
        companies::{self, Company},
        genres::Scope,
    },
    shared::{self, Actor},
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
    .api_route("/v1/studios",get_with(search,|op|shared::authenticated("Catalog",op)
        .id("studioSearch").summary("Search studios and networks")
        .description("List credited TMDB studios and networks, optionally filtering by name. Each result includes its kind, numeric ID as a string and distinct title count. Use kind and value in the studio detail path.")
        .response::<200,Json<StudioSearch>>()))
    .api_route("/v1/studios/tmdb/{kind}/{id}",get_with(studio,|op|shared::authenticated("Catalog",op)
        .id("studioTitles").summary("Browse a studio or network")
        .description("Use company or network and its TMDB ID. Published movies, series, anime and collections appear once each, newest first. Follow next as offset.")
        .response::<200,Json<StudioTitles>>()))
    .api_route("/v1/genres",get_with(genres,|op|shared::authenticated("Catalog",op)
        .id("genres").summary("List genres and distinct title counts")
        .description("Case-insensitive genre groups, alphabetically by name. Defaults to screen titles. Use group=music for artists and album groups. Follow next as offset.")
        .response::<200,Json<Genres>>()))
    .api_route("/v1/genres/titles",get_with(titles,|op|shared::authenticated("Catalog",op)
        .id("genreTitles").summary("Browse titles in a genre")
        .description("Use a genre name and the same group as /v1/genres. Defaults to screen titles. Each saved title appears once, newest first. Read its UUID at /v1/catalog/{id}. Follow next as offset.")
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
pub(super) struct GenreCount {
    pub name: String,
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

/// Distinct titles per genre name, by name or else most titles first.
pub(super) async fn genre_counts(
    pool: &PgPool,
    kinds: &[&str],
    page: Option<(i64, i64)>,
) -> sqlx::Result<Vec<GenreCount>> {
    let (items, anime) = stored(kinds);
    let (limit, offset) = page.map_or((None, 0), |(limit, offset)| (Some(limit), offset));
    sqlx::query_as(
        "SELECT min(t.name) AS name,count(DISTINCT g.item_id) AS titles
         FROM terms t JOIN item_genres g ON g.genre_id=t.id JOIN items i ON i.id=g.item_id
         WHERE t.family='genre' AND i.kind=ANY($1::item_kind[])
           AND (i.kind<>'show' OR EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND s.anime=ANY($2)))
         GROUP BY lower(t.name) ORDER BY lower(t.name) LIMIT $3 OFFSET $4",
    )
    .bind(items)
    .bind(anime)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

async fn search(
    _: Actor,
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
    _: Actor,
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
    _: Actor,
    State(pool): State<PgPool>,
    Query(q): Query<GenreQuery>,
) -> Result<Json<Genres>, ApiError> {
    let (limit, offset) = Page {
        limit: q.limit,
        offset: q.offset,
    }
    .bounds()?;
    let kinds = group(q.group.as_deref())?;
    let mut items = genre_counts(&pool, &kinds, Some((limit + 1, offset)))
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(Genres {
        next: next(&mut items, limit, offset),
        items,
    }))
}
async fn titles(
    _: Actor,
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
    let (stored_kinds, anime) = stored(&kinds);
    let mut items: Vec<DirectoryTitle> = sqlx::query_as(concat!(
        "SELECT i.uuid AS id,",
        api_kind!(),
        " AS kind,i.title,i.date FROM items i
         WHERE i.id IN (SELECT g.item_id FROM terms t JOIN item_genres g ON g.genre_id=t.id
             WHERE t.family='genre' AND lower(t.name)=lower($3))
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
