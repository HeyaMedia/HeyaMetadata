use super::{
    ApiError, Problem,
    shared::{Actor, PendingDecision, authenticated, pending_decision},
};
use crate::catalog::flows::{self, Submission};
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use heya_metadata_api::{
    ClientLimits, CompletionPage, Cursor, Lookup, LookupResult, LookupState, StoppedProvider,
};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/lookups",post_with(submit,|op|authenticated("Requests",op)
            .id("submitLookup").summary("Resolve a library item")
            .description("Retry the identical body with the same installation-scoped key. A 202 returns a durable lookup at Location. For needs_selection, submit a fresh key, evidence.kind and exactly one of entity_id (local hit) or candidate (provider hit). A ready result links to the catalogue. Optional sections continue independently. Send Heya-Queue: none when the queue is full: the service answers from what it holds or already asks for, and returns 204, recording nothing, for a lookup that needs a new provider request.")
            .response::<200,Json<LookupResult>>().response::<202,Json<PendingDecision>>()
            .response::<204,()>()
            .response::<409,Json<Problem>>().response::<429,Json<Problem>>()))
        .api_route("/v1/lookups/fingerprint",post_with(fingerprint,|op|authenticated("Requests",op)
            .id("lookupFingerprint").summary("Identify a track by Chromaprint")
            .description("Send duration and compressed Chromaprint with a new request key. Results use private lookup receipts and require explicit selection. Only a digest and the results remain after processing.")
            .response::<200,Json<LookupResult>>().response::<202,Json<PendingDecision>>()
            .response::<409,Json<Problem>>().response::<429,Json<Problem>>()))
        .api_route("/v1/lookups/{request_id}",get_with(status,|op|authenticated("Requests",op)
            .id("lookupStatus").summary("Recover a private lookup")
            .description("Available for 30 days after completion, independent of provider cache refreshes.")
            .response::<200,Json<LookupResult>>()))
        .api_route("/v1/limits",get_with(limits,|op|authenticated("Requests",op)
            .id("clientLimits").summary("Read this installation's limits")
            .description("The queue limit counts lookups waiting on providers. The request limit counts requests in progress. Pace lookups by both; a 429 names the one that was hit (queue_full or too_many_requests) and carries Retry-After.")
            .response::<200,Json<ClientLimits>>()))
        .api_route("/v1/providers/stopped",get_with(stopped,|op|authenticated("Requests",op)
            .id("stoppedProviders").summary("Read the providers that are not asked now")
            .description("Empty while everything runs. Items that need a stopped provider wait and go on by themselves.")
            .response::<200,Json<Vec<StoppedProvider>>>()))
        .api_route("/v1/completions",get_with(completions,|op|authenticated("Requests",op)
            .id("lookupCompletions").summary("Read private lookup completions")
            .description("Read lookups that finished after returning pending. Immediate outcomes remain available by ID. Use this installation's own stream_id and after=next. On 409, reconcile outstanding lookups by ID. Catalogue revisions use a separate cursor on /v1/changes.")
            .response::<200,Json<CompletionPage>>().response::<409,Json<Problem>>()))
}

#[derive(Deserialize, JsonSchema)]
struct LookupPath {
    request_id: Uuid,
}

async fn submit(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    Extension(jobs): Extension<riverqueue::Client>,
    headers: HeaderMap,
    Json(input): Json<Lookup>,
) -> Result<Response, ApiError> {
    let queue = headers.get("heya-queue").is_none_or(|v| v != "none");
    // The headers can be one behind, which saves the client a trip.
    let (answer, room) = tokio::join!(
        flows::submit(&pool, &jobs, client, input, queue),
        crate::limits::queue(&pool, client),
    );
    Ok(with_queue(room, reply(answer)))
}

async fn fingerprint(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    Extension(jobs): Extension<riverqueue::Client>,
    Json(input): Json<heya_metadata_api::FingerprintLookup>,
) -> Result<Response, ApiError> {
    let answer = reply(flows::fingerprint(&pool, &jobs, client, input).await);
    Ok(with_queue(
        crate::limits::queue(&pool, client).await,
        answer,
    ))
}

/// Every lookup answer, refusals included, says how full the queue is.
pub(super) fn with_queue(
    room: anyhow::Result<(u32, u32)>,
    answer: Result<Response, ApiError>,
) -> Response {
    let mut response = answer.unwrap_or_else(IntoResponse::into_response);
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
    }
    if let Ok((open, limit)) = room {
        let headers = response.headers_mut();
        headers.insert("heya-queue-open", open.into());
        headers.insert("heya-queue-limit", limit.into());
    }
    response
}

async fn limits(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    request: HeaderMap,
) -> Result<Json<ClientLimits>, ApiError> {
    let (queue_open, queue_limit) = crate::limits::queue(&pool, client)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(ClientLimits {
        queue_open,
        queue_limit,
        requests_open: crate::limits::requests_open(&request),
        request_limit: crate::limits::CLIENT_REQUESTS,
    }))
}

async fn stopped(
    _: Actor,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<StoppedProvider>>, ApiError> {
    crate::stats::stopped(&pool)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

fn reply(result: anyhow::Result<Submission>) -> Result<Response, ApiError> {
    match result.map_err(ApiError::unavailable)? {
        Submission::Invalid => Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")),
        Submission::Conflict => Err(ApiError::new(StatusCode::CONFLICT, "idempotency_conflict")),
        Submission::NeedsPlace => Ok(StatusCode::NO_CONTENT.into_response()),
        Submission::Full => Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "queue_full")),
        Submission::Paused => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_paused",
        )),
        Submission::Expired => Err(ApiError::new(StatusCode::NOT_FOUND, "candidate_not_found")),
        Submission::Result(result) => {
            if matches!(result.state, LookupState::Pending) {
                Ok(pending_decision("lookups", result.request_id))
            } else if let Some(id) = result.entity_id {
                Ok((
                    [(header::LOCATION, format!("/v1/catalog/{id}"))],
                    Json(result),
                )
                    .into_response())
            } else {
                Ok(Json(result).into_response())
            }
        }
    }
}

async fn status(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    Path(p): Path<LookupPath>,
) -> Result<Json<LookupResult>, ApiError> {
    flows::status(&pool, client, p.request_id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "request_not_found"))
}

async fn completions(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    Query(cursor): Query<Cursor>,
) -> Result<Json<CompletionPage>, ApiError> {
    if !cursor.valid() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters"));
    }
    flows::page(&pool, client, &cursor)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "reset_cursor"))
}
