//! HTTP behaviour shared by the catalog and legacy movie routes.
use super::{ApiError, Problem};
use crate::clients;
use aide::OperationInput;
use axum::{
    Json,
    extract::FromRequestParts,
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use heya_metadata_api::Discovery;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn authenticated<'a>(
    tag: &'static str,
    op: aide::transform::TransformOperation<'a>,
) -> aide::transform::TransformOperation<'a> {
    op.tag(tag)
        .security_requirement("serverToken")
        .response::<400, Json<Problem>>()
        .response::<401, Json<Problem>>()
        .response::<404, Json<Problem>>()
        .response::<503, Json<Problem>>()
}

pub(super) struct Actor(pub Uuid);
impl OperationInput for Actor {}
impl FromRequestParts<PgPool> for Actor {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, ApiError> {
        let unauthorized = || ApiError::new(StatusCode::UNAUTHORIZED, "invalid_token");
        let (scheme, token) = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .ok_or_else(unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(unauthorized());
        }
        clients::identify(pool, token)
            .await
            .map_err(ApiError::unavailable)?
            .map(Self)
            .ok_or_else(unauthorized)
    }
}

pub(super) fn validate_evidence(input: &Discovery) -> Result<(), ApiError> {
    // PostgreSQL text and JSONB reject NUL. Catch it before catalogue queries
    // or admission so malformed input stays a client error.
    if input.query.as_deref().is_some_and(|q| q.contains('\0'))
        || input
            .ids
            .iter()
            .any(|(scheme, id)| scheme.contains('\0') || id.contains('\0'))
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters"));
    }
    Ok(())
}

pub(super) fn conditional(
    headers: HeaderMap,
    tag: String,
    item: impl serde::Serialize,
    fresh: bool,
) -> Result<Response, ApiError> {
    let matched = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == tag);
    let mut res = if matched {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(item).into_response()
    };
    res.headers_mut().insert(header::ETAG, tag.parse().unwrap());
    res.headers_mut().insert(
        "x-heya-freshness",
        if fresh { "fresh" } else { "stale" }.parse().unwrap(),
    );
    Ok(res)
}

pub(super) fn accepted(request_id: Uuid, body: impl serde::Serialize) -> Response {
    pending(format!("/v1/requests/{request_id}"), body)
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct PendingDecision {
    state: PendingState,
    request_id: Uuid,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PendingState {
    Pending,
}

pub(super) fn pending_decision(resource: &str, request_id: Uuid) -> Response {
    pending(
        format!("/v1/{resource}/{request_id}"),
        PendingDecision {
            state: PendingState::Pending,
            request_id,
        },
    )
}

fn pending(location: String, body: impl Serialize) -> Response {
    (
        StatusCode::ACCEPTED,
        [
            (header::LOCATION, location),
            (header::RETRY_AFTER, "2".to_owned()),
        ],
        Json(body),
    )
        .into_response()
}
