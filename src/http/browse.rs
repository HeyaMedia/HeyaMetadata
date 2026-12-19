//! Opt-in catalogue. GETs only read saved data. Lookups require a
//! same-origin POST for a verified link between two local identities.
use super::ApiError;
mod audio;
mod availability;
pub(super) mod cache;
pub(super) mod companies;
mod data;
mod discography;
mod gallery;
pub(super) mod genres;
pub(super) mod graph;
mod home;
mod images;
mod language;
mod musicbrainz;
use images::{backdrop, original, preview, thumbnail, tmdb};
mod open;
mod outlets;
mod record;
mod search;
mod sections;
mod sites;
mod song;
mod studios;
mod tracks;
mod youtube;
use super::ui::{self, active, esc, icon, plural};
use crate::catalog::{
    self,
    model::{Detail, Image, Rating},
};
use axum::{
    Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, Response},
    routing::get,
};
use serde::Deserialize;
use sqlx::PgPool;
use std::fmt::Write;
use uuid::Uuid;

// Visibility of local-only controls follows the router, never a request header.
// Actions themselves are only registered on the loopback router.
tokio::task_local! { static LOCAL_CONTROLS: bool; }

fn local_controls() -> bool {
    LOCAL_CONTROLS.try_with(|local| *local).unwrap_or(false)
}

pub fn routes(local: bool) -> Router<PgPool> {
    let pages = Router::new()
        .route("/", get(home::landing))
        .route("/catalog", get(index))
        .route("/download", get(home::download))
        .route("/catalog/suggest", get(search::suggest))
        .route("/catalog/tiles", get(more))
        .route("/catalog/{id}", get(record::detail))
        .route("/music/connections", get(graph::explore))
        .route("/music/brainz", get(musicbrainz::directory))
        .route("/music/brainz/{kind}/{id}", get(musicbrainz::page))
        .route("/catalog/{id}/graph", get(graph::page))
        .route("/catalog/{id}/graph.json", get(graph::data))
        .route("/providers", get(providers))
        .route("/genres", get(genres::screen))
        .route("/genres/{name}", get(genres::screen_genre))
        .route("/genres/{name}/tiles", get(genres::screen_tiles))
        .route("/music/genres", get(genres::music))
        .route("/music/genres/{name}", get(genres::music_genre))
        .route("/music/genres/{name}/tiles", get(genres::music_tiles))
        .route("/studios", get(companies::index))
        .route("/studios/{scheme}/{kind}/{value}", get(companies::page))
        .route(
            "/studios/{scheme}/{kind}/{value}/tiles",
            get(companies::tiles),
        );
    let router = if local {
        pages
            .route("/catalog/{id}/queue", axum::routing::post(tracks::queue))
            .route(
                "/catalog/{parent}/youtube/{id}",
                get(youtube::status).post(youtube::request),
            )
            .route(
                "/catalog/{parent}/preview/{id}",
                get(audio::status).post(audio::request),
            )
            .route(
                "/catalog/{id}/grouping",
                axum::routing::post(discography::review),
            )
            .route(
                "/catalog/{parent}/lookup/{id}",
                get(open::status).post(open::request),
            )
            .route_layer(middleware::from_fn(local_only))
    } else {
        pages
    };
    router.route_layer(middleware::from_fn(
        move |req: Request, next: Next| async move {
            let response = LOCAL_CONTROLS.scope(local, next.run(req)).await;
            page_headers(response)
        },
    ))
}

pub(super) fn local_host(headers: &axum::http::HeaderMap) -> Option<axum::http::uri::Authority> {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())?;
    (matches!(host.host(), "localhost" | "127.0.0.1" | "[::1]") && !host.as_str().contains('@'))
        .then_some(host)
}

/// The catalogue's content security policy, for its pages and its error pages.
const CSP: &str = "default-src 'none'; connect-src 'self'; media-src https://cdnt-preview.dzcdn.net; frame-src https://www.youtube-nocookie.com; style-src 'self'; script-src 'self'; font-src 'self'; img-src 'self' https://i.ytimg.com https://image.tmdb.org https://coverartarchive.org https://archive.org https://*.archive.org https://cdn-images.dzcdn.net https://e-cdns-images.dzcdn.net https://resources.tidal.com https://assets.fanart.tv https://i.discogs.com https://artworks.thetvdb.com https://static.tvmaze.com https://s4.anilist.co https://media.kitsu.app https://*.mzstatic.com; frame-ancestors 'none'; form-action 'self'; base-uri 'none'";

/// A browser that meets an error sees a page in the site's layout with the
/// same status. Scripts and API clients keep the JSON problem.
pub(super) async fn errors(req: Request, next: Next) -> Response {
    let browser = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    let local = local_host(req.headers()).is_some();
    let response = next.run(req).await;
    let status = response.status();
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| {
            // Handler problems are JSON. Axum's own rejections are plain text.
            v.as_bytes().starts_with(b"application/json") || v.as_bytes().starts_with(b"text/plain")
        });
    if !browser || !json || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap_or_default();
    let code = serde_json::from_slice::<super::Problem>(&body)
        .map(|p| p.code)
        .unwrap_or_default();
    let mut page = axum::response::IntoResponse::into_response(error_page(status, &code, local));
    *page.status_mut() = status;
    let headers = page.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    page
}

fn error_page(status: StatusCode, code: &str, local: bool) -> Html<String> {
    let (title, text) = match status.as_u16() {
        404 => (
            "Nothing here",
            "This address is not in the catalogue. It may have moved, or the link may be mistyped.",
        ),
        400 | 422 => (
            "That address does not look right",
            "Part of the request could not be read. Check the link and try again.",
        ),
        403 => (
            "Not available here",
            "This page is only open on the local catalogue.",
        ),
        408 | 504 => (
            "That took too long",
            "The catalogue did not answer in time. Try again in a moment.",
        ),
        503 => (
            "The catalogue is taking a break",
            "It cannot reach its data right now. Try again shortly.",
        ),
        _ => (
            "Something went wrong",
            "The request could not be completed. Try again, or start from the catalogue.",
        ),
    };
    let mut out = format!(
        r#"<section class="error-page"><div class="error-code" aria-hidden="true">{}</div><div class="error-copy"><p class="eyebrow">Error {}{}</p><h1>{title}</h1><p>{text}</p>"#,
        status.as_u16(),
        status.as_u16(),
        if code.is_empty() {
            String::new()
        } else {
            format!(" · {}", esc(&code.replace('_', " ")))
        }
    );
    if local {
        write!(
            out,
            r#"<form class="studio-search" role="search" action="/catalog">{}<input type="search" name="q" placeholder="Search the catalogue…" aria-label="Search the catalogue" maxlength="256" autocomplete="off"></form><div class="error-actions"><a class="action" href="/catalog">Browse the catalogue</a><a class="ghost" href="/">Go home</a></div>"#,
            icon("search")
        )
        .unwrap();
    } else {
        out.push_str(r#"<div class="error-actions"><a class="action" href="/docs">Read the API docs</a></div>"#);
    }
    out.push_str("</div></section>");
    let title = format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error")
    );
    ui::page(&title, if local { "" } else { "public" }, "", out)
}

async fn local_only(req: Request, next: Next) -> Result<Response, StatusCode> {
    let host = local_host(req.headers()).ok_or(StatusCode::FORBIDDEN)?;
    if req.method() == axum::http::Method::POST
        && (req
            .headers()
            .get(header::ORIGIN)
            .is_none_or(|o| o != format!("http://{host}").as_str())
            || req.headers().get("x-heya-local").is_none_or(|h| {
                h != if req.uri().path().ends_with("/grouping") {
                    "review"
                } else if req.uri().path().contains("/youtube/") {
                    "youtube"
                } else if req.uri().path().ends_with("/queue") {
                    "queue"
                } else if req.uri().path().contains("/preview/") {
                    "preview"
                } else {
                    "lookup"
                }
            }))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

fn page_headers(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    res.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    res
}

fn label(kind: &str) -> &'static str {
    match kind {
        "movie" => "Movie",
        "tv" => "TV show",
        "anime" => "Anime",
        "collection" => "Collection",
        "episode" => "Episode",
        "anime_episode" => "Anime episode",
        "season" => "Season",
        "anime_season" => "Anime season",
        "artist" => "Artist",
        "release" => "Release",
        "release_group" => "Album",
        "recording" => "Recording",
        "work" => "Composition",
        "person" => "Person",
        _ => "Record",
    }
}

fn group(kind: &str) -> &'static str {
    match kind {
        "movie" => "movies",
        "collection" => "collections",
        "anime" | "anime_episode" | "anime_season" => "anime",
        "tv" | "season" | "episode" => "tv",
        "person" => "people",
        _ => "music",
    }
}
fn glyph(kind: &str) -> &'static str {
    match group(kind) {
        "movies" => "movie",
        "collections" => "layers",
        "music" if matches!(kind, "release" | "release_group" | "recording") => "album",
        "music" => "music",
        "people" => "person",
        "anime" => "anime",
        _ => "tv",
    }
}
pub(super) const GROUPS: [(&str, &str, &str); 7] = [
    ("", "All", "grid"),
    ("movies", "Movies", "movie"),
    ("tv", "TV Shows", "tv"),
    ("anime", "Anime", "anime"),
    ("music", "Music", "music"),
    ("people", "People", "person"),
    ("collections", "Collections", "layers"),
];
fn group_name(key: &str) -> &'static str {
    GROUPS
        .iter()
        .find(|r| r.0 == key)
        .map(|r| r.1)
        .unwrap_or("All")
}
fn cover(art: &[Image]) -> Option<String> {
    art.iter()
        .filter(|a| {
            matches!(
                a.category.as_str(),
                "poster"
                    | "movieposter"
                    | "tvposter"
                    | "front"
                    | "profile"
                    | "artistthumb"
                    | "still"
                    | "cover"
                    | "entry_poster"
            )
        })
        .filter_map(|a| thumbnail(a).map(|url| (a, url)))
        .min_by_key(|(a, _)| {
            (
                match a.language.as_deref() {
                    Some("en" | "en-US") => 0,
                    None | Some("und" | "xx") => 1,
                    _ => 2,
                },
                std::cmp::Reverse(a.likes.unwrap_or(0)),
                !matches!(a.source.as_str(), "tmdb" | "deezer" | "tidal"),
                a.category != "poster",
                std::cmp::Reverse(a.width),
            )
        })
        .map(|(_, url)| url)
}
fn vinyl(name: &str) -> String {
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(3)
        .collect();
    format!(
        r#"<span class="art square vinyl" aria-hidden="true"><span>{}</span></span>"#,
        esc(&initials)
    )
}
fn poster(url: Option<&str>, kind: &str, lazy: bool) -> String {
    let image = url
        .map(|url| {
            format!(
                r#"<img {} src="{}" alt="">"#,
                if lazy { "loading=\"lazy\"" } else { "" },
                esc(url)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<span class="art {}">{}{image}</span>"#,
        shape(kind),
        icon(glyph(kind))
    )
}
/// A heavily blurred copy of the artwork that tints the top of the page.
fn ambient(url: Option<&str>) -> String {
    url.map(|url| {
        format!(
            r#"<div class="ambient" aria-hidden="true"><img src="{}" alt="" decoding="async"></div>"#,
            esc(url)
        )
    })
    .unwrap_or_default()
}
fn shape(kind: &str) -> &'static str {
    match kind {
        "artist" | "recording" | "work" | "release" | "release_group" => "square",
        "episode" | "anime_episode" => "still",
        _ => "portrait",
    }
}
fn score(ratings: &[Rating]) -> Option<&Rating> {
    ratings
        .iter()
        .find(|r| r.system == "Internet Movie Database")
        .or_else(|| ratings.iter().find(|r| r.system == "TMDB"))
        .or_else(|| ratings.first())
}
fn score_html(r: &Rating) -> String {
    format!(
        r#"<span class="rating" title="{} · {} out of {}">{}{:.1}{}</span>"#,
        esc(&r.system),
        r.value,
        r.scale,
        icon("star"),
        r.value,
        if r.scale == 10.0 {
            String::new()
        } else {
            format!("/{}", r.scale)
        }
    )
}
fn time(minutes: i32) -> String {
    if minutes >= 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    }
}
fn duration(ms: i64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
fn summary(detail: &Detail) -> Option<String> {
    match detail {
        Detail::Movie(f) => f.runtime.map(time),
        Detail::Tv(s) | Detail::Anime(s) => s.seasons.map(|n| plural(n, "season")),
        Detail::Episode(e) | Detail::AnimeEpisode(e) => {
            Some(format!("S{:02} E{:02}", e.season, e.episode))
        }
        Detail::Season(s) | Detail::AnimeSeason(s) => s.episode_count.map(|n| plural(n, "episode")),
        Detail::Artist(a) => a.area.clone(),
        Detail::Person(p) => p.department.clone(),
        Detail::Release(r) => r
            .country
            .as_deref()
            .map(|code| if code == "XW" { "Worldwide" } else { code }.to_owned()),
        Detail::Recording(r) => r.duration_ms.map(duration),
        Detail::Work(w) => w.category.clone(),
        _ => None,
    }
}
/// A genre's page, which shows every title in it. Music genres have their own.
fn genre_path(scope: genres::Scope, genre: &str) -> String {
    let mut uri = reqwest::Url::parse("http://localhost").expect("fixed URL");
    uri.set_path(scope.base());
    uri.path_segments_mut().expect("base URL").push(genre);
    uri.as_str()["http://localhost".len()..].to_owned()
}
fn genre_href(scope: genres::Scope, genre: &str) -> String {
    esc(&genre_path(scope, genre))
}
fn genre_link(scope: genres::Scope, genre: &str) -> String {
    format!(
        r#"<a class="genre" href="{}">{}</a>"#,
        genre_href(scope, genre),
        esc(genre)
    )
}
/// Music genres are browsed apart from films, shows and anime.
fn genre_scope(kind: &str) -> genres::Scope {
    if group(kind) == "music" {
        genres::Scope::Music
    } else {
        genres::Scope::Screen
    }
}
fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Filters {
    q: String,
    group: String,
    provider: String,
    /// Matched case-insensitively, as providers capitalise genres differently.
    genre: String,
    sort: String,
    offset: i64,
    /// Tiles per request. The page sends PAGE; the browser asks for more as it scrolls.
    limit: i64,
}
impl Filters {
    fn limit(&self) -> i64 {
        if self.limit == 0 { PAGE } else { self.limit }
    }
    /// Normalises the filters and rejects anything out of range.
    fn check(&mut self) -> Result<(), ApiError> {
        if self.sort.is_empty() {
            self.sort = Self::default_sort(&self.group).into()
        }
        self.q = self.q.trim().to_owned();
        self.genre = self.genre.trim().to_owned();
        if self.q.len() > 256
            || self.provider.len() > 64
            || self.genre.len() > 80
            || !GROUPS.iter().any(|g| g.0 == self.group)
            || !SORTS.iter().any(|s| s.0 == self.sort)
            || !(0..=100_000).contains(&self.offset)
            || !(1..=MORE).contains(&self.limit())
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// Where the browser fetches the next tiles of this listing.
    fn more(&self) -> String {
        let mut uri = reqwest::Url::parse("http://localhost/catalog/tiles").expect("fixed URL");
        for (k, v) in [
            ("group", self.group.as_str()),
            ("q", &self.q),
            ("provider", &self.provider),
            ("genre", &self.genre),
            ("sort", &self.sort),
        ] {
            if !v.is_empty() {
                uri.query_pairs_mut().append_pair(k, v);
            }
        }
        uri.as_str()["http://localhost".len()..].to_owned()
    }
    fn default_sort(group: &str) -> &'static str {
        if group == "music" {
            "newest"
        } else {
            "category"
        }
    }

    fn url(&self, group: &str, sort: &str, offset: i64) -> String {
        let mut uri = reqwest::Url::parse("http://localhost/catalog").expect("fixed URL");
        for (k, v) in [
            ("group", group),
            ("q", &self.q),
            ("provider", &self.provider),
            ("genre", &self.genre),
            (
                "sort",
                if sort == Self::default_sort(group) {
                    ""
                } else {
                    sort
                },
            ),
        ] {
            if !v.is_empty() {
                uri.query_pairs_mut().append_pair(k, v);
            }
        }
        if offset > 0 {
            uri.query_pairs_mut()
                .append_pair("offset", &offset.to_string());
        }
        esc(&uri.as_str()["http://localhost".len()..])
    }
}
const PAGE: i64 = 24;
/// The most tiles one request for more may ask for.
const MORE: i64 = 96;
/// Long lists send this many tiles with the page and fetch the rest.
const FIRST: i64 = 48;

/// A shelf of tiles. When it holds fewer than `total`, `more` is where the
/// browser fetches the rest, in blocks, as the viewer scrolls.
fn shelf(group: &str, rows: &[data::Tile], total: i64, more: Option<&str>) -> String {
    let mut out = format!(r#"<ul class="shelf" data-group="{group}""#);
    if let Some(url) = more.filter(|_| total > rows.len() as i64) {
        write!(out, r#" data-total="{total}" data-more="{}""#, esc(url)).unwrap();
    }
    out.push('>');
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&tile(row, i >= 10, group));
    }
    out + "</ul>"
}

/// The part of a list the browser asks for next.
#[derive(Deserialize)]
struct Slice {
    #[serde(default)]
    section: String,
    offset: i64,
    limit: i64,
}

impl Slice {
    fn check(&self) -> Result<(), ApiError> {
        if (0..=100_000).contains(&self.offset) && (1..=MORE).contains(&self.limit) {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

/// More tiles for a shelf, as bare list items.
fn fragment(rows: &[data::Tile], group: &str) -> Html<String> {
    Html(rows.iter().map(|row| tile(row, true, group)).collect())
}

/// The catalogue's next tiles, for the same filters as the page.
async fn more(
    State(pool): State<PgPool>,
    Query(mut filter): Query<Filters>,
) -> Result<Html<String>, ApiError> {
    filter.check()?;
    let rows = data::tiles(&pool, &filter)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(fragment(&rows, &filter.group))
}
const SORTS: [(&str, &str); 4] = [
    ("category", "Media type"),
    ("title", "Title A–Z"),
    ("newest", "Newest first"),
    ("oldest", "Oldest first"),
];

fn spotlight(rows: &[data::Tile]) -> String {
    let mut featured: Vec<_> = rows
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "movie" | "anime" | "tv" | "artist"))
        .filter_map(|r| backdrop(&r.art).map(|img| (r, img)))
        .collect();
    featured.sort_by_key(|(r, _)| {
        std::cmp::Reverse(match r.detail.as_deref() {
            Some(Detail::Movie(f)) => f.popularity.unwrap_or(0.0) as i64,
            _ => 0,
        })
    });
    let mut seen = std::collections::BTreeSet::new();
    let (mut picks, extra): (Vec<_>, Vec<_>) = featured
        .into_iter()
        .partition(|(r, _)| seen.insert(&r.kind));
    picks.extend(extra);
    picks.truncate(5);
    if picks.is_empty() {
        return String::new();
    }
    // The ambient image follows the visible slide.
    let mut html = ambient(Some(picks[0].1.as_str()));
    html.push_str(
        r#"<section class="spotlight" aria-label="Featured titles" aria-roledescription="carousel">"#,
    );
    let mut steps = String::new();
    for (i, (row, img)) in picks.iter().enumerate() {
        let mut info = vec![];
        if let Some(r) = row.ratings.as_deref().and_then(|v| score(v)) {
            info.push(score_html(r))
        }
        if let Some(y) = &row.year {
            info.push(esc(y))
        }
        if let Some(text) = row.detail.as_deref().and_then(summary) {
            info.push(esc(&text))
        }
        if let Some(genres) = &row.genres {
            info.extend(genres.iter().take(2).map(|g| esc(g)))
        }
        let name = esc(&row.title);
        let heading = gallery::heading(&row.title, &row.kind, "en-US", &row.art, i != 0);
        let source = if i == 0 {
            "fetchpriority=\"high\" src"
        } else {
            "loading=\"lazy\" src"
        };
        let hidden = if i == 0 { "" } else { "hidden" };
        write!(
            html,
            r#"<article class="slide" {hidden} aria-label="{name}">
           <img class="scene" {source}="{}" alt="">
           <div class="slide-body"><h2>{heading}</h2><div class="byline">{}</div><p>{}</p>
           <a class="action" href="/catalog/{}">View details{}</a></div>
        </article>"#,
            esc(img),
            info.join("<i></i>"),
            esc(row.overview.as_deref().unwrap_or_default()),
            row.id,
            icon("go")
        )
        .unwrap();
        write!(
            steps,
            r#"<button aria-label="Show {name}" aria-pressed="{}" data-offset="{i}"></button>"#,
            i == 0
        )
        .unwrap();
    }
    if picks.len() > 1 {
        write!(html,r#"<div class="slides-nav js-only">{steps}<button class="prev" aria-label="Previous title">{}</button><button class="next" aria-label="Next title">{}</button></div>"#,icon("left"),icon("right")).unwrap();
    }
    html + "</section>"
}

/// One catalogue tile. Studio and network pages reuse it.
fn tile(row: &data::Tile, lazy: bool, group: &str) -> String {
    let date = match row.detail.as_deref() {
        _ if group == "music" && row.kind == "artist" && row.sort_date.is_some() => {
            format!(
                " · Latest {}",
                esc(row.sort_date.as_deref().unwrap_or_default())
            )
        }
        Some(Detail::Artist(a)) => a
            .area
            .as_deref()
            .map(|s| format!(" · {}", esc(s)))
            .unwrap_or_default(),
        None if row.kind == "artist" => " · Credit only".to_owned(),
        _ => row
            .year
            .as_ref()
            .map(|y| format!(" · {}", esc(y)))
            .unwrap_or_default(),
    };
    let rating = row
        .ratings
        .as_deref()
        .and_then(|v| score(v))
        .map(score_html)
        .unwrap_or_default();
    let sources = if row.providers == 0 {
        String::from("Credit only")
    } else {
        plural(row.providers, "source")
    };
    let image = match cover(&row.art) {
        None if row.kind == "artist" => vinyl(&row.title),
        cover => poster(cover.as_deref(), &row.kind, lazy),
    };
    let extra = if row.kind == "artist" {
        row.year.clone().unwrap_or_default()
    } else {
        row.detail.as_deref().and_then(summary).unwrap_or_default()
    };
    format!(
        r#"<li><a class="tile" href="/catalog/{}">{image}<span class="tile-text"><span class="caption">{}</span><span class="meta">{}{date}</span></span><span class="extra">{}</span><span class="score">{rating}</span><span class="source-count">{}{sources}</span></a></li>"#,
        row.id,
        esc(&row.title),
        label(&row.kind),
        esc(&extra),
        icon("layers")
    )
}

async fn index(
    State(pool): State<PgPool>,
    Query(mut filter): Query<Filters>,
) -> Result<Html<String>, ApiError> {
    filter.check()?;
    filter.limit = PAGE;
    let (rows, mirrored) = tokio::join!(
        data::tiles(&pool, &filter),
        musicbrainz::suggestions(&filter)
    );
    let rows = rows.map_err(ApiError::unavailable)?;
    let total = rows.first().map_or(0, |r| r.total);
    let searching = !filter.q.is_empty();
    let mut out = String::new();
    let heading = if searching {
        format!("Results for “{}”", esc(&filter.q))
    } else if !filter.genre.is_empty() {
        // Name the genre the way the titles themselves spell it.
        let key = filter.genre.to_lowercase();
        let name = rows
            .iter()
            .filter_map(|r| r.genres.as_deref())
            .flatten()
            .find(|g| g.to_lowercase() == key)
            .unwrap_or(&filter.genre);
        esc(name)
    } else if !filter.provider.is_empty() {
        esc(ui::provider(&filter.provider))
    } else if !filter.group.is_empty() {
        group_name(&filter.group).to_owned()
    } else {
        if filter.offset == 0 && filter.sort == "category" {
            out.push_str(&spotlight(&rows));
        }
        "Catalogue".into()
    };
    write!(
        out,
        r#"<div class="catalogue" id="catalogue"><div class="title-row"><h1>{heading}</h1>"#
    )
    .unwrap();
    if mirrored.is_empty() {
        write!(out, r#"<span class="total">{total}</span>"#).unwrap();
    } else {
        if total > 0 {
            write!(out, r#"<span class="total">{total} in Heya</span>"#).unwrap();
        }
        out.push_str(&musicbrainz::directory_link(&filter.q));
    }
    if !filter.genre.is_empty() {
        write!(
            out,
            r#"<span class="genre-tag">{}Genre</span>"#,
            icon("tag")
        )
        .unwrap();
    }
    if searching || !filter.provider.is_empty() || !filter.genre.is_empty() {
        write!(
            out,
            r#"<a class="reset" href="/catalog">{}Clear</a>"#,
            icon("close")
        )
        .unwrap();
    }
    out.push_str(r#"</div><div class="toolbar"><nav class="tabs" aria-label="Media type">"#);
    let tab_sort = if filter.sort == Filters::default_sort(&filter.group) {
        ""
    } else {
        &filter.sort
    };
    for (key, name, glyph) in GROUPS {
        write!(
            out,
            r#"<a href="{}"{}>{}{name}</a>"#,
            filter.url(key, tab_sort, 0),
            active(key == filter.group),
            icon(glyph)
        )
        .unwrap();
    }
    out.push_str(
        r#"</nav><div class="tools"><details class="sort"><summary aria-label="Sort catalogue">"#,
    );
    out.push_str(&icon("sort"));
    out.push_str(SORTS.iter().find(|s| s.0 == filter.sort).unwrap().1);
    out.push_str(&icon("down"));
    out.push_str("</summary><div>");
    for (key, name) in SORTS {
        write!(
            out,
            r#"<a href="{}"{}>{name}</a>"#,
            filter.url(&filter.group, key, 0),
            active(filter.sort == key)
        )
        .unwrap();
    }
    write!(out,r#"</div></details><div role="group" aria-label="Catalogue layout" class="view-switch js-only"><button aria-label="Grid view" aria-pressed="true" data-view="grid">{}</button><button aria-label="List view" aria-pressed="false" data-view="list">{}</button></div></div></div>"#,icon("grid"),icon("list")).unwrap();
    // Matching studios and networks come first. A search that finds only
    // those is not empty.
    let strip = if searching {
        companies::strip(&pool, &filter.q).await?
    } else {
        String::new()
    };
    out.push_str(&strip);
    if rows.is_empty() && strip.is_empty() && mirrored.is_empty() {
        write!(out,r#"<div class="empty">{}<h2>No records found</h2><a href="/catalog">Browse the catalogue</a></div>"#,icon("search")).unwrap();
    }
    // From the first page the browser fills in the rest as it scrolls. The
    // page links remain for browsers without scripts and later pages.
    let more = (filter.offset == 0).then(|| filter.more());
    if !rows.is_empty() {
        out.push_str(&shelf(&filter.group, &rows, total, more.as_deref()));
    }
    if filter.offset > 0 || filter.offset + PAGE < total {
        out.push_str(if more.is_some() {
            r#"<nav class="paging virtual" aria-label="Pages">"#
        } else {
            r#"<nav class="paging" aria-label="Pages">"#
        });
        for (n, title) in [
            (filter.offset - PAGE, "Previous"),
            (filter.offset + PAGE, "Next"),
        ] {
            if n >= 0 && n < total {
                write!(
                    out,
                    r#"<a href="{}">{title}</a>"#,
                    filter.url(&filter.group, &filter.sort, n)
                )
                .unwrap();
            }
        }
        out.push_str("</nav>");
    }
    out.push_str(&musicbrainz::section(&filter.q, &mirrored, &rows));
    out.push_str("</div>");
    let area = if filter.provider.is_empty() {
        "catalog"
    } else {
        "providers"
    };
    Ok(ui::page(
        if filter.group.is_empty() {
            "Catalogue"
        } else {
            group_name(&filter.group)
        },
        area,
        &filter.q,
        out,
    ))
}

async fn providers(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    let rows:Vec<(String,i64,i64)>=sqlx::query_as(
        "SELECT provider,count(distinct entity_id),count(*) FROM (
            SELECT provider,entity_id FROM source_record WHERE document IS NOT NULL AND entity_id IS NOT NULL
            UNION ALL SELECT provider,entity_id FROM imported_source
         ) s JOIN entity e ON s.entity_id=e.id WHERE NOT retired GROUP BY provider ORDER BY provider")
         .fetch_all(&pool).await.map_err(ApiError::unavailable)?;
    let most = rows.iter().map(|r| r.1).max().unwrap_or(1).max(1);
    let mut out = format!(
        r#"<div class="page-title"><h1>Providers</h1><span class="total">{}</span></div><p class="lead">Browse published records by their contributing source.</p><div class="provider-grid">"#,
        rows.len()
    );
    for (p, n, observations) in rows {
        let f = Filters {
            provider: p.clone(),
            ..Default::default()
        };
        // The bar compares each provider's reach with the widest one.
        let share = (n * 100 / most).max(2);
        write!(
            out,
            r#"<a class="provider-card" data-provider="{}" href="{}">{}<span class="provider-name"><b>{}</b><small>{}</small></span>{}<span class="provider-stats"><strong>{n}</strong> {} · {}</span><svg class="share" viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true"><rect width="100" height="4" rx="2"/><rect width="{share}" height="4" rx="2"/></svg></a>"#,
            esc(&p),
            f.url("", "category", 0),
            ui::mark(&p),
            esc(ui::provider(&p)),
            ui::role(&p),
            icon("right"),
            if n == 1 { "record" } else { "records" },
            plural(observations, "contribution")
        )
        .unwrap();
    }
    out.push_str("</div>");
    Ok(ui::page("Providers", "providers", "", out))
}
