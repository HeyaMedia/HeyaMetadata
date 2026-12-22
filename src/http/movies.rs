use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use riverqueue::Client;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Problem,
    shared::{self, Actor, authenticated},
};
use crate::movies::{self, Admission, Key, Progress, Receipt, Snapshot};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/movies/tmdb/{id}",
            get_with(get_movie, |op| {
                authenticated("Movies",op)
                    .id("getMovie")
                    .summary("Read the last successful TMDB movie snapshot")
                    .description(
                        "Never enqueues work. X-Heya-Freshness is fresh or stale. \
                        Supply the returned ETag as If-None-Match to skip an unchanged response.",
                    )
                    .response::<200, Json<Snapshot>>()
                    .response::<304, ()>()
            }),
        )
        .api_route(
            "/v1/movies/tmdb/{id}/ensure",
            post_with(ensure_movie, |op| {
                authenticated("Movies",op)
                    .id("ensureMovie")
                    .summary("Return a fresh movie or request one fetch")
                    .description(
                        "A 202 includes a private status URL in Location. A cached miss \
                        returns 404. A failed request returns 409 until an operator retries it.",
                    )
                    .response::<200, Json<Snapshot>>()
                    .response::<202, Json<Receipt>>()
                    .response::<409, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/batch",
            post_with(status_batch, |op| {
                authenticated("Requests", op)
                    .id("requestStatusBatch")
                    .summary("Check up to 32 private receipts in one request")
                    .description("Send an array of request IDs. The response maps known IDs to their status. Expired and unknown IDs are omitted.")
                    .response::<200, Json<ReceiptStatuses>>()
            }),
        )
        .api_route(
            "/v1/requests/{request_id}",
            get_with(status, |op| {
                authenticated("Requests",op)
                    .id("requestStatus")
                    .summary("Inspect your request until the next refresh")
                    .description(
                        "States are queued, running, ready, missing or failed. When ready, \
                        repeat the original discovery to confirm all identifiers or read the requested record. A receipt belongs to one client and expires on the next refresh.",
                    )
                    .response::<200, Json<Progress>>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
struct MoviePath {
    /// Positive TMDB movie ID.
    #[schemars(range(min = 1))]
    id: i64,
}

#[derive(Deserialize, JsonSchema)]
struct MovieOptions {
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    language: Option<String>,
}

impl MovieOptions {
    fn key(&self, path: MoviePath) -> Result<Key, ApiError> {
        Key::new(path.id, self.language.as_deref().unwrap_or("en-US"))
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_movie_or_language"))
    }
}

#[derive(Deserialize, JsonSchema)]
struct RequestPath {
    request_id: Uuid,
}

async fn get_movie(
    _: Actor,
    State(pool): State<PgPool>,
    Path(path): Path<MoviePath>,
    Query(query): Query<MovieOptions>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (snapshot, fresh) = movies::get(&pool, &query.key(path)?)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    let tag = format!(
        "\"tmdb-{}-{}-{}\"",
        snapshot.movie.id, snapshot.language, snapshot.revision
    );
    shared::conditional(headers, tag, snapshot, fresh)
}
async fn ensure_movie(
    Actor(caller): Actor,
    State(pool): State<PgPool>,
    Extension(jobs): Extension<Client>,
    Path(path): Path<MoviePath>,
    Query(query): Query<MovieOptions>,
) -> Result<Response, ApiError> {
    let key = query.key(path)?;
    let result = movies::ensure(&pool, &jobs, caller, &key, false)
        .await
        .map_err(ApiError::unavailable)?;
    match result {
        Admission::Fresh => {
            let (movie, _) = movies::get(&pool, &key)
                .await
                .map_err(ApiError::unavailable)?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
            Ok(Json(movie).into_response())
        }
        Admission::Pending(receipt) => Ok(shared::accepted(receipt.request_id, receipt)),
        Admission::Missing => Err(ApiError::new(StatusCode::NOT_FOUND, "upstream_not_found")),
        Admission::Failed | Admission::NotFailed => Err(ApiError::new(
            StatusCode::CONFLICT,
            "operator_retry_required",
        )),
        Admission::Full => Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "queue_full")),
        Admission::Paused => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_paused",
        )),
    }
}

type ReceiptStatuses = std::collections::BTreeMap<Uuid, Progress>;

async fn status_batch(
    Actor(caller): Actor,
    State(pool): State<PgPool>,
    Json(ids): Json<Vec<Uuid>>,
) -> Result<Json<ReceiptStatuses>, ApiError> {
    if !(1..=32).contains(&ids.len()) || ids.iter().any(Uuid::is_nil) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_receipts"));
    }
    movies::progress_batch(&pool, caller, &ids)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn status(
    Actor(caller): Actor,
    State(pool): State<PgPool>,
    Path(path): Path<RequestPath>,
) -> Result<Json<Progress>, ApiError> {
    movies::progress(&pool, caller, path.request_id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "request_not_found"))
}
