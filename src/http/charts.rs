//! Lists of titles for a start page, as the worker read them last.
use super::{ApiError, shared};
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/charts",
            get_with(index, |op| {
                shared::open("Catalog", op)
                    .id("charts")
                    .summary("List the charts")
                    .description("The trending, popular and coming titles that there are lists of, and the genres, studios and networks that have one. Read a list at /v1/charts/ and its path.")
                    .response::<200, Json<Charts>>()
            }),
        )
        .api_route(
            "/v1/charts/{group}/{list}",
            get_with(front, |op| {
                shared::open("Catalog", op)
                    .id("chart")
                    .summary("Read a chart")
                    .description("The titles of one list in their order: movies or shows with trending, popular or upcoming, anime with airing, popular, upcoming, best or movies, albums with new, upcoming or popular, artists with popular. An id is there when the title has a record. Follow next as offset.")
                    .response::<200, Json<Chart>>()
            }),
        )
        .api_route(
            "/v1/charts/{group}/{part}/{id}",
            get_with(part, |op| {
                shared::open("Catalog", op)
                    .id("chartOf")
                    .summary("Read the chart of a genre, studio or network")
                    .description("The best known titles: movies with genre or studio, shows with genre or network, and the TMDB number that /v1/charts lists. Follow next as offset.")
                    .response::<200, Json<Chart>>()
            }),
        )
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Charts {
    charts: Vec<Front>,
    genres: ByGroup,
    studios: Vec<Named>,
    networks: Vec<Named>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct Front {
    path: String,
    /// movie, show, album or artist.
    kind: String,
    count: i64,
    updated_at: Option<String>,
}
#[derive(Default, Serialize, Deserialize, JsonSchema)]
struct ByGroup {
    movies: Vec<Named>,
    shows: Vec<Named>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct Named {
    /// TMDB's number.
    id: i64,
    name: String,
    logo: Option<String>,
    path: String,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Chart {
    path: String,
    /// The genre, studio or network.
    name: Option<String>,
    updated_at: Option<String>,
    items: Vec<ChartItem>,
    next: Option<i64>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct ChartItem {
    position: i32,
    /// movie, show, album or artist.
    kind: String,
    /// The record at /v1/catalog/{id}, when there is one.
    id: Option<Uuid>,
    /// By provider: tmdb for films and shows, musicbrainz for music. A show with a
    /// record has its tvdb number too.
    ids: BTreeMap<String, String>,
    /// Whether a show is an anime. Empty while it has no record.
    anime: Option<bool>,
    title: String,
    /// The artist of an album.
    artist: Option<String>,
    date: Option<String>,
    overview: Option<String>,
    poster: Option<String>,
    backdrop: Option<String>,
    /// From 0 to 10.
    rating: Option<f32>,
    votes: Option<i32>,
    genres: Vec<String>,
}
#[derive(Deserialize, JsonSchema)]
struct ChartPage {
    /// Page size, 1–100. Defaults to 40.
    limit: Option<i64>,
    /// Zero-based offset, 0–10,000.
    offset: Option<i64>,
}
#[derive(Deserialize, JsonSchema)]
struct FrontPath {
    group: String,
    list: String,
}
#[derive(Deserialize, JsonSchema)]
struct PartPath {
    group: String,
    part: String,
    id: u32,
}
#[derive(sqlx::FromRow)]
struct Listed {
    path: String,
    kind: String,
    name: Option<String>,
    logo: Option<String>,
    count: i64,
    updated_at: Option<String>,
}
#[derive(sqlx::FromRow)]
struct Row {
    position: i32,
    kind: String,
    id: Option<Uuid>,
    provider: String,
    key: String,
    tvdb: Option<String>,
    anime: Option<bool>,
    title: String,
    artist: Option<String>,
    date: Option<String>,
    overview: Option<String>,
    poster: Option<String>,
    backdrop: Option<String>,
    rating: Option<f32>,
    votes: Option<i32>,
    genres: Vec<String>,
}

const FRONT: [&str; 15] = [
    "movies/trending",
    "movies/popular",
    "movies/upcoming",
    "shows/trending",
    "shows/popular",
    "shows/upcoming",
    "anime/airing",
    "anime/popular",
    "anime/upcoming",
    "anime/best",
    "anime/movies",
    "albums/new",
    "albums/upcoming",
    "albums/popular",
    "artists/popular",
];

fn unknown() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "chart_not_found")
}

/// A list that is still being filled is not kept by any cache on the way.
fn answer(filled: bool, body: impl Serialize) -> Response {
    if filled {
        return Json(body).into_response();
    }
    ([(CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn index(State(pool): State<PgPool>) -> Result<Response, ApiError> {
    let rows: Vec<Listed> = sqlx::query_as(
        "SELECT c.path,c.kind::text AS kind,c.name,c.logo,
             (SELECT count(*) FROM chart_items i WHERE i.chart_id=c.id) AS count,
             to_char(c.fetched_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at
         FROM charts c WHERE c.fetched_at IS NOT NULL ORDER BY c.position",
    )
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    let mut lists = Charts {
        charts: vec![],
        genres: ByGroup::default(),
        studios: vec![],
        networks: vec![],
    };
    for row in rows {
        let parts: Vec<&str> = row.path.split('/').collect();
        let (Some(name), [group, part, id]) = (&row.name, &parts[..]) else {
            lists.charts.push(Front {
                path: row.path,
                kind: row.kind,
                count: row.count,
                updated_at: row.updated_at,
            });
            continue;
        };
        let list = match (*group, *part) {
            ("movies", "genre") => &mut lists.genres.movies,
            ("shows", "genre") => &mut lists.genres.shows,
            (_, "studio") => &mut lists.studios,
            _ => &mut lists.networks,
        };
        list.push(Named {
            id: id.parse().unwrap_or_default(),
            name: name.clone(),
            logo: row.logo.clone(),
            path: row.path.clone(),
        });
    }
    let filled = lists.charts.len() == FRONT.len()
        && !lists.studios.is_empty()
        && !lists.networks.is_empty();
    Ok(answer(filled, lists))
}

async fn front(
    State(pool): State<PgPool>,
    Path(at): Path<FrontPath>,
    Query(page): Query<ChartPage>,
) -> Result<Response, ApiError> {
    let path = format!("{}/{}", at.group, at.list);
    if !FRONT.contains(&path.as_str()) {
        return Err(unknown());
    }
    let chart = read(&pool, path, page).await?.ok_or_else(unknown)?;
    Ok(answer(!chart.items.is_empty(), chart))
}

async fn part(
    State(pool): State<PgPool>,
    Path(at): Path<PartPath>,
    Query(page): Query<ChartPage>,
) -> Result<Response, ApiError> {
    let path = format!("{}/{}/{}", at.group, at.part, at.id);
    let chart = read(&pool, path, page).await?.ok_or_else(unknown)?;
    Ok(answer(!chart.items.is_empty(), chart))
}

/// A list that was not read yet is empty. Only a front list is known then.
async fn read(pool: &PgPool, path: String, page: ChartPage) -> Result<Option<Chart>, ApiError> {
    let (limit, offset) = (page.limit.unwrap_or(40), page.offset.unwrap_or_default());
    if !(1..=100).contains(&limit) || !(0..=10000).contains(&offset) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters"));
    }
    let head: Option<(i32, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id,name,to_char(fetched_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
         FROM charts WHERE path=$1",
    )
    .bind(&path)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let Some((id, name, updated_at)) = head else {
        return Ok(FRONT.contains(&path.as_str()).then_some(Chart {
            path,
            name: None,
            updated_at: None,
            items: vec![],
            next: None,
        }));
    };
    // The picture of an artist and the year of an album come from their records.
    let mut rows: Vec<Row> = sqlx::query_as(
        "SELECT c.position,h.kind::text AS kind,CASE WHEN r.read THEN i.uuid END AS id,
             c.provider,c.key,CASE WHEN h.kind='show' AND r.read THEN
                 (SELECT min(t.value) FROM external_ids t WHERE t.item_id=i.id AND t.kind='show'
                    AND t.provider='tvdb') END AS tvdb,
             CASE WHEN r.read THEN (SELECT w.anime FROM shows w WHERE w.item_id=i.id) END AS anime,
             c.title,c.artist,coalesce(c.date,nullif(i.date,'')) AS date,c.overview,
             coalesce(c.poster,CASE WHEN h.kind='artist' THEN
                 (SELECT coalesce(a.thumbnail_url,a.url) FROM artwork a WHERE a.item_id=i.id
                    AND a.type IN ('poster','artistthumb','profile')
                  ORDER BY a.type='profile',a.provider<>'deezer',a.position,a.id LIMIT 1) END) AS poster,
             c.backdrop,c.rating,c.votes,c.genres
         FROM charts h JOIN chart_items c ON c.chart_id=h.id
         LEFT JOIN external_ids x ON x.kind=h.kind AND x.provider=c.provider AND x.value=c.key
         LEFT JOIN items i ON i.id=x.item_id
         LEFT JOIN LATERAL (SELECT EXISTS(SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)
             OR EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND s.changed_at IS NOT NULL) AS read) r ON true
         WHERE h.id=$1 ORDER BY c.position LIMIT $2 OFFSET $3",
    )
    .bind(id)
    .bind(limit + 1)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(Some(Chart {
        path,
        name,
        updated_at,
        next: more.then_some(offset + limit),
        items: rows
            .into_iter()
            .map(|row| ChartItem {
                position: row.position,
                kind: row.kind,
                id: row.id,
                ids: std::iter::once((row.provider, row.key))
                    .chain(row.tvdb.map(|id| ("tvdb".to_owned(), id)))
                    .collect(),
                anime: row.anime,
                title: row.title,
                artist: row.artist,
                date: row.date,
                overview: row.overview,
                poster: row.poster,
                backdrop: row.backdrop,
                rating: row.rating,
                votes: row.votes,
                genres: row.genres,
            })
            .collect(),
    }))
}
