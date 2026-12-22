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
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use heya_metadata_api::{CompletionPage, Cursor, Lookup, LookupResult, LookupState};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/lookups",post_with(submit,|op|authenticated("Requests",op)
            .id("submitLookup").summary("Resolve a library item")
            .description("Retry the identical body with the same installation-scoped key. A 202 returns a durable lookup at Location. For needs_selection, submit a fresh key, evidence.kind and exactly one of entity_id (local hit) or candidate (provider hit). A ready result links to the catalogue. Optional sections continue independently.")
            .response::<200,Json<LookupResult>>().response::<202,Json<PendingDecision>>()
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
    Json(input): Json<Lookup>,
) -> Result<Response, ApiError> {
    reply(flows::submit(&pool, &jobs, client, input).await)
}

async fn fingerprint(
    Actor(client): Actor,
    State(pool): State<PgPool>,
    Extension(jobs): Extension<riverqueue::Client>,
    Json(input): Json<heya_metadata_api::FingerprintLookup>,
) -> Result<Response, ApiError> {
    reply(flows::fingerprint(&pool, &jobs, client, input).await)
}

fn reply(result: anyhow::Result<Submission>) -> Result<Response, ApiError> {
    match result.map_err(ApiError::unavailable)? {
        Submission::Invalid => Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")),
        Submission::Conflict => Err(ApiError::new(StatusCode::CONFLICT, "idempotency_conflict")),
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
