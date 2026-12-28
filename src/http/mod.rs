mod activity;
pub(crate) mod browse;
mod catalog;
mod charts;
mod concerts;
mod contract;
mod directory;
mod error;
mod exchange;
mod facts;
mod flows;
mod health;
mod keep;
mod movies;
mod notes;
mod orders;
mod page;
mod reach;
mod recommendations;
mod releases;
mod seo;
mod shared;
mod ui;

use std::time::Instant;

use aide::{
    axum::{ApiRouter, routing::get_with},
    openapi::OpenApi,
};
use axum::{
    Json, Router,
    extract::{MatchedPath, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use sha2::Digest;
use sqlx::PgPool;
use tower_http::compression::{
    CompressionLayer,
    predicate::{NotForContentType, Predicate, SizeAbove},
};
use uuid::Uuid;

use crate::stats::{self, Stats};
use error::{ApiError, Problem};

pub fn documented() -> (Router<PgPool>, OpenApi) {
    let mut spec = OpenApi::default();
    spec.info.title = crate::TITLE.into();
    spec.info.version = crate::VERSION.into();
    let router = ApiRouter::new()
        .api_route(
            "/health/live",
            get_with(health::live, |op| {
                op.id("liveness")
                    .tag("Service")
                    .summary("Check the HTTP process")
                    .response::<200, Json<health::Health>>()
            }),
        )
        .api_route(
            "/health/ready",
            get_with(health::ready, |op| {
                op.id("readiness")
                    .tag("Service")
                    .summary("Check PostgreSQL and migrations")
                    .response::<200, Json<health::Health>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/stats",
            get_with(statistics, |op| {
                op.id("statistics")
                    .tag("Service")
                    .summary("Read service and queue counts")
                    .response::<200, Json<Stats>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route("/stats/activity",get_with(activity::recent, |op| {
            op.id("recentActivity").tag("Service")
                .summary("Read the last 30 provider jobs and recent throughput")
                .description("Counts retained provider generations, including confirmed misses. Private searches are excluded. Only the local catalogue exposes published titles and entity IDs.")
                .response::<200, Json<activity::Activity>>()
                .response::<503, Json<Problem>>()
        }))
        .merge(movies::routes())
        .merge(catalog::routes())
        .merge(directory::routes())
        .merge(charts::routes())
        .merge(recommendations::routes())
        .merge(flows::routes())
        .merge(exchange::routes())
        .merge(orders::routes())
        .merge(reach::routes())
        .merge(concerts::routes())
        .merge(facts::routes())
        .finish_api_with(&mut spec, |api| {
            api.security_scheme(
                "serverToken",
                aide::openapi::SecurityScheme::Http {
                    scheme: "bearer".into(),
                    bearer_format: None,
                    description: Some(
                        "Only older clients reading their completion feed need a token.".into(),
                    ),
                    extensions: Default::default(),
                },
            )
        });
    contract::describe(&mut spec);
    (router, spec)
}

// Only fixed, public assets are read from disk in a local debug session.
// A packaged binary always has an embedded copy.
macro_rules! asset {
    ($path:literal, $mime:literal) => {
        get(|| async {
            let bytes = axum::body::Bytes::from_static(include_bytes!($path));
            #[cfg(debug_assertions)]
            let bytes = if std::env::var_os("HEYA_METADATA_DEV_ASSETS").is_some() {
                let file = concat!(env!("CARGO_MANIFEST_DIR"), "/src/http/", $path);
                tokio::fs::read(file)
                    .await
                    .map(axum::body::Bytes::from)
                    .unwrap_or(bytes)
            } else {
                bytes
            };
            // Asset addresses carry no content hash, so caches check back hourly.
            let kept = if cfg!(debug_assertions) {
                "no-cache"
            } else {
                "public, max-age=3600, stale-while-revalidate=86400"
            };
            ([("content-type", $mime), ("cache-control", kept)], bytes)
        })
    };
}

pub use browse::warm;
pub(crate) use releases::follow as follow_releases;

/// The pictures of Heya on its own pages. Their addresses name the version.
/// Where the art in them comes from is in shots/SOURCES.md.
async fn shot(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    macro_rules! shots {
        ($($file:literal),*) => {
            match name.as_str() {
                $($file => include_bytes!(concat!("shots/", $file)).as_slice(),)*
                _ => return ApiError::new(StatusCode::NOT_FOUND, "not_found").into_response(),
            }
        };
    }
    let bytes = shots!(
        "home.webp",
        "film.webp",
        "series.webp",
        "music.webp",
        "player.webp",
        "books.webp",
        "reader.webp",
        "admin.webp",
        "share.jpg"
    );
    let mime = if name.ends_with(".jpg") {
        "image/jpeg"
    } else {
        "image/webp"
    };
    (
        [
            ("content-type", mime),
            ("cache-control", "public, max-age=31536000, immutable"),
        ],
        axum::body::Bytes::from_static(bytes),
    )
        .into_response()
}

/// Zstandard, Brotli or gzip for text, whichever the client offers, at levels that cost little time. Pictures, fonts
/// and event streams stay as they are, as does what is compressed already.
pub(crate) fn compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(
        SizeAbove::new(256)
            .and(NotForContentType::IMAGES)
            .and(NotForContentType::SSE)
            .and(NotForContentType::const_new("font/")),
    )
}

/// The description of the API only changes with the program.
fn description(spec: &OpenApi) -> anyhow::Result<axum::routing::MethodRouter> {
    let body = axum::body::Bytes::from(serde_json::to_vec(spec)?);
    let tag = format!("W/\"{}\"", hex::encode(&sha2::Sha256::digest(&body)[..12]));
    Ok(get(move |headers: axum::http::HeaderMap| async move {
        let kept = [("etag", tag.as_str()), ("cache-control", DOCS)];
        if matches_tag(&headers, &tag) {
            return (StatusCode::NOT_MODIFIED, kept).into_response();
        }
        (kept, [("content-type", "application/json")], body).into_response()
    }))
}

const DOCS: &str = "public, max-age=3600, stale-while-revalidate=86400";

/// The address at which everybody reaches a path.
pub(crate) fn public_address(path: &str) -> String {
    ui::public(path)
}

/// Whether the caller already has the answer with this weak tag.
pub(crate) fn matches_tag(headers: &axum::http::HeaderMap, tag: &str) -> bool {
    let bare = tag.trim_start_matches("W/");
    headers
        .get_all("if-none-match")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|one| one == "*" || one.trim_start_matches("W/") == bare)
}

/// The website and the API. `musicbrainz` is the read-only pool of the public
/// MusicBrainz API, when that is answered here too.
pub fn router(pool: PgPool, musicbrainz: Option<PgPool>) -> anyhow::Result<Router> {
    crate::edge::note_in(&pool);
    let (api, spec) = documented();
    let docs = scalar_api_reference::axum::router(
        "/docs",
        &serde_json::json!({
            "url": "/openapi.json", "withDefaultFonts": false,
            "showDeveloperTools": "never", "agent": { "disabled": true },
        }),
    );
    let app = api
        .merge(browse::routes())
        .merge(seo::routes())
        .route("/shots/{name}", get(shot))
        .route("/status", get(page::index))
        .route("/icons.svg", asset!("icons.svg", "image/svg+xml"))
        .route("/mark.svg", asset!("mark.svg", "image/svg+xml"))
        .route("/favicon.ico", asset!("mark.svg", "image/svg+xml"))
        .route("/providers.svg", asset!("providers.svg", "image/svg+xml"))
        .route(
            "/graph.js",
            asset!("graph.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/catalogue.js",
            asset!("catalogue.js", "text/javascript; charset=utf-8"),
        )
        .route("/fonts/dm.woff2", asset!("fonts/dm.woff2", "font/woff2"))
        .route(
            "/fonts/manrope.woff2",
            asset!("fonts/manrope.woff2", "font/woff2"),
        )
        .route("/share.css", asset!("share.css", "text/css; charset=utf-8"))
        .route(
            "/share.js",
            asset!("share.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/status.css",
            asset!("status.css", "text/css; charset=utf-8"),
        )
        .with_state(pool)
        .route("/openapi.json", description(&spec)?)
        .merge(
            docs.route_layer(middleware::map_response(async |mut page: Response| {
                page.headers_mut()
                    .insert("cache-control", HeaderValue::from_static(DOCS));
                page
            })),
        )
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "route_not_found") })
        .layer(middleware::from_fn(browse::errors))
        .layer(middleware::from_fn(browse::identify))
        .layer(middleware::from_fn(crate::limits::gate));
    // Its errors stay JSON for browsers too, because caches keep some of them.
    let app = match musicbrainz {
        Some(reader) => app.merge(crate::musicbrainz::api::public(reader)),
        None => app,
    };
    let app = app
        .layer(middleware::from_fn(access_log))
        .layer(compression());
    browse::cache::attach(app)
}

async fn statistics(State(pool): State<PgPool>) -> Result<Json<Stats>, ApiError> {
    let mut stats = stats::shared(&pool).await.map_err(ApiError::unavailable)?;
    stats.image_cache = browse::cache::stats().await;
    Ok(Json(stats))
}

pub(crate) fn too_many_requests() -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_requests")
}

async fn access_log(request: Request, next: Next) -> Response {
    let id = Uuid::new_v4().to_string();
    let start = Instant::now();
    let method = request.method().clone();
    // Log the route pattern only. The URL can contain private identifiers or signed grants.
    let path = request.extensions().get::<MatchedPath>().cloned();
    let private = request.uri().path().starts_with("/v1/");
    let no_cache = private || matches!(request.uri().path(), "/stats" | "/stats/activity");
    let uri = request.uri().clone();
    let response = next.run(request).await;
    let route = path.as_ref().map_or("-", MatchedPath::as_str);
    let (mut response, open) = keep::mark(route, &method, &uri, response).await;
    if private
        && response
            .headers()
            .get("content-type")
            .is_none_or(|t| t != "application/json")
    {
        let status = response.status();
        let problem = match status {
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                Some(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters"))
            }
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Some(ApiError::new(status, "expected_json")),
            StatusCode::PAYLOAD_TOO_LARGE => Some(ApiError::new(status, "payload_too_large")),
            StatusCode::REQUEST_TIMEOUT => Some(ApiError::new(status, "request_timeout")),
            _ => None,
        };
        if let Some(problem) = problem {
            response = problem.into_response();
        }
    }
    // Documents say for themselves how long everybody may keep them.
    let public = open
        || route.starts_with("/v1/documents/")
            && (response.status() == StatusCode::OK || response.status().is_redirection());
    // What does not say how long it holds would be kept by a proxy as that
    // sees fit, also an error or something that is still being fetched.
    let silent = !response.headers().contains_key("cache-control");
    if no_cache && !public || silent {
        response.headers_mut().insert(
            "cache-control",
            HeaderValue::from_static("private, no-store"),
        );
    }
    // A caller that is too fast always learns how long to wait.
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .entry("retry-after")
            .or_insert(HeaderValue::from_static("10"));
    }
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
        .headers_mut()
        .insert("x-request-id", id.parse().unwrap());
    tracing::info!(%id, %method, route,
        status = response.status().as_u16(), duration_ms = start.elapsed().as_millis(), "request");
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn live_and_docs_are_available_without_a_database() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let app = router(pool, None).unwrap();
        for path in [
            "/health/live",
            "/docs",
            "/docs/scalar.js",
            "/openapi.json",
            "/missing",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(res.headers().contains_key("x-request-id"));
            assert_eq!(res.status(), if path == "/missing" { 404 } else { 200 });
            let keeps = res.headers()["cache-control"].to_str().unwrap().to_owned();
            let docs = path.starts_with("/docs") || path == "/openapi.json";
            assert_eq!(
                keeps,
                if docs { DOCS } else { "private, no-store" },
                "{path}"
            );
            assert_eq!(
                res.headers().get(header::X_CONTENT_TYPE_OPTIONS),
                Some(&HeaderValue::from_static("nosniff")),
                "{path}"
            );
            let body = to_bytes(res.into_body(), 16 << 20).await.unwrap();
            assert!(!body.is_empty());
            if path == "/openapi.json" {
                let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(spec["paths"]["/stats"]["get"]["operationId"], "statistics");
                assert!(spec["paths"]["/health/ready"]["get"]["responses"]["503"].is_object());
            }
        }
    }

    #[tokio::test]
    async fn share_deezer_requires_same_site_action_header() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let app = router(pool, None).unwrap();
        let req = Request::builder()
            .method(axum::http::Method::POST)
            .uri(format!("/share/{}/deezer", Uuid::new_v4()))
            .header(header::ORIGIN, "https://evil.example")
            .header(header::USER_AGENT, "Googlebot/2.1")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            res.headers().get(header::X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
    }
}
