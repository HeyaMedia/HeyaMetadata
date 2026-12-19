//! Authenticated, local-only reverse lookups for the catalogue.
use super::{
    ApiError,
    browse::{
        companies::{self, Company},
        genres::Scope,
    },
    shared::{self, Actor},
};
use crate::{
    archive::{self, ClickHouse},
    catalog::search::Query as CatalogQuery,
};
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json as DbJson};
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

async fn published_titles(
    kinds: &[&str],
    company: Option<(&str, &str)>,
    genre: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<DirectoryTitle>, ApiError> {
    let db = ClickHouse::connect().map_err(ApiError::unavailable)?;
    let rows = CatalogQuery {
        kinds,
        company,
        genre,
        language: "en-US",
        sort: "newest",
        limit: limit + 1,
        offset,
        ..Default::default()
    }
    .page(&db, None)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(rows
        .data
        .into_iter()
        .filter_map(|row| {
            Some(DirectoryTitle {
                id: row.id?,
                kind: row.kind,
                title: row.title,
                date: (!row.date.is_empty()).then_some(row.date),
            })
        })
        .collect())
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
    if archive::catalog_enabled() {
        let studio = companies::published_company(&id.kind, &id.id)
            .await?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
        let mut items = published_titles(
            &Scope::Screen.kinds(),
            Some((&id.kind, &id.id)),
            "",
            limit,
            offset,
        )
        .await?;
        return Ok(Json(StudioTitles {
            studio,
            next: next(&mut items, limit, offset),
            items,
        }));
    }
    let link = serde_json::json!({"relation":companies::relation(&id.kind),"target":{"scheme":"tmdb","kind":id.kind,"value":id.id}});
    let pattern = serde_json::json!([link]);
    let (name,total,DbJson(mut items)):(Option<String>,i64,DbJson<Vec<DirectoryTitle>>)=sqlx::query_as(
        "WITH hits AS (
          SELECT DISTINCT ON (p.entity_id) p.entity_id id,e.kind,p.body->>'title' title,
            nullif(p.body->>'date','') date,
            (SELECT l->>'title' FROM jsonb_array_elements(p.links) l WHERE l @> $2 LIMIT 1) name
          FROM projection p JOIN entity e ON p.entity_id=e.id AND NOT e.retired
          WHERE e.kind IN ('movie','tv','anime','collection') AND p.links @> $1
          ORDER BY p.entity_id,(p.language='en-US') DESC,p.language)
        SELECT min(name),count(*),coalesce((SELECT jsonb_agg(t) FROM
           (SELECT id,kind,title,date FROM hits ORDER BY date DESC NULLS LAST,lower(title),id LIMIT $3 OFFSET $4) t),'[]')
        FROM hits")
        .bind(DbJson(pattern)).bind(DbJson(link)).bind(limit+1).bind(offset).fetch_one(&pool).await.map_err(ApiError::unavailable)?;
    let name = name.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    Ok(Json(StudioTitles {
        studio: Company {
            name,
            kind: id.kind,
            value: id.id,
            titles: total,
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
    let mut items = if archive::catalog_enabled() {
        let db = ClickHouse::connect().map_err(ApiError::unavailable)?;
        super::browse::genres::published(&db, &kinds, Some((limit + 1, offset)))
            .await
            .map_err(ApiError::unavailable)?
            .into_iter()
            .map(|g| GenreCount {
                name: g.name,
                titles: g.titles,
            })
            .collect()
    } else {
        sqlx::query_as(concat!(
            include_str!("genres.sql"),
            "
      SELECT mode() WITHIN GROUP (ORDER BY g) AS name,count(DISTINCT id) AS titles FROM saved
      CROSS JOIN LATERAL jsonb_array_elements_text(body->'genres') g WHERE btrim(g)<>''
      GROUP BY lower(g) ORDER BY lower(g) LIMIT $2 OFFSET $3"
        ))
        .bind(kinds)
        .bind(limit + 1)
        .bind(offset)
        .fetch_all(&pool)
        .await
        .map_err(ApiError::unavailable)?
    };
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
    let mut items = if archive::catalog_enabled() {
        published_titles(&kinds, None, genre, limit, offset).await?
    } else {
        sqlx::query_as(concat!(
            include_str!("genres.sql"),
            "
      SELECT id,kind,body->>'title' AS title,nullif(body->>'date','') AS date FROM saved
      WHERE EXISTS(SELECT FROM jsonb_array_elements_text(body->'genres') g WHERE lower(g)=lower($2))
      ORDER BY date DESC NULLS LAST,lower(body->>'title'),id LIMIT $3 OFFSET $4"
        ))
        .bind(kinds)
        .bind(genre)
        .bind(limit + 1)
        .bind(offset)
        .fetch_all(&pool)
        .await
        .map_err(ApiError::unavailable)?
    };
    Ok(Json(GenreTitles {
        next: next(&mut items, limit, offset),
        items,
    }))
}
