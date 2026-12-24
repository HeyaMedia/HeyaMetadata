mod activity;
pub(crate) mod browse;
mod catalog;
mod contract;
mod directory;
mod error;
mod exchange;
mod flows;
mod health;
mod lyrics;
mod movies;
mod orders;
mod page;
mod recommendations;
mod seo;
mod shared;
mod subtitles;
mod ui;

use std::time::Instant;

use aide::{
    axum::{ApiRouter, routing::get_with},
    openapi::OpenApi,
};
use axum::{
    Json, Router,
    extract::{MatchedPath, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use tower_http::compression::CompressionLayer;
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
        .merge(recommendations::routes())
        .merge(flows::routes())
        .merge(exchange::routes())
        .merge(subtitles::routes())
        .merge(lyrics::routes())
        .merge(orders::routes())
        .finish_api_with(&mut spec, |api| {
            api.security_scheme(
                "serverToken",
                aide::openapi::SecurityScheme::Http {
                    scheme: "bearer".into(),
                    bearer_format: None,
                    description: Some(
                        "Generate one token per Heya installation with client add.".into(),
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
            (
                [
                    ("content-type", $mime),
                    (
                        "cache-control",
                        "public, max-age=3600, stale-while-revalidate=86400",
                    ),
                ],
                bytes,
            )
        })
    };
}

pub use browse::warm;

pub fn router(pool: PgPool) -> anyhow::Result<Router> {
    let jobs = riverqueue::Client::builder(pool.clone()).build()?;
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
        .route(
            "/status.css",
            asset!("status.css", "text/css; charset=utf-8"),
        )
        .with_state(pool)
        .layer(axum::Extension(jobs))
        .route("/openapi.json", get(move || async move { Json(spec) }))
        .merge(docs)
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "route_not_found") })
        .layer(middleware::from_fn(browse::errors))
        .layer(middleware::from_fn(browse::identify))
        .layer(middleware::from_fn(crate::limits::gate))
        .layer(middleware::from_fn(access_log))
        // Brotli or gzip for every client, local or behind the proxy.
        .layer(CompressionLayer::new());
    browse::cache::attach(app)
}

async fn statistics(State(pool): State<PgPool>) -> Result<Json<Stats>, ApiError> {
    let mut stats = stats::read(&pool).await.map_err(ApiError::unavailable)?;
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
    let mut response = next.run(request).await;
    if private
        && response
            .headers()
            .get("content-type")
            .is_none_or(|t| t != "application/json")
    {
        use axum::response::IntoResponse;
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
    // Only documents say for themselves how long everybody may keep them.
    let public = path
        .as_ref()
        .is_some_and(|p| p.as_str().starts_with("/v1/documents/"))
        && (response.status() == StatusCode::OK || response.status().is_redirection());
    if no_cache && !public {
        response.headers_mut().insert(
            "cache-control",
            axum::http::HeaderValue::from_static("private, no-store"),
        );
    }
    response
        .headers_mut()
        .insert("x-request-id", id.parse().unwrap());
    tracing::info!(%id, %method, route = path.as_ref().map_or("-", MatchedPath::as_str),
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
        let app = router(pool).unwrap();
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
            let body = to_bytes(res.into_body(), 16 << 20).await.unwrap();
            assert!(!body.is_empty());
            if path == "/openapi.json" {
                let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(spec["paths"]["/stats"]["get"]["operationId"], "statistics");
                assert!(spec["paths"]["/health/ready"]["get"]["responses"]["503"].is_object());
            }
        }
    }
}
