//! HTTP behaviour shared by the catalog and legacy movie routes.
use super::{ApiError, Problem};
use aide::OperationInput;
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

/// A read for everybody. It takes no token.
pub(super) fn open<'a>(
    tag: &'static str,
    op: aide::transform::TransformOperation<'a>,
) -> aide::transform::TransformOperation<'a> {
    op.tag(tag)
        .response::<400, Json<Problem>>()
        .response::<404, Json<Problem>>()
        .response::<429, Json<Problem>>()
        .response::<503, Json<Problem>>()
}

pub(super) struct Reader {
    visitor: String,
}
impl OperationInput for Reader {}
impl FromRequestParts<PgPool> for Reader {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _pool: &PgPool) -> Result<Self, ApiError> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip());
        Ok(Self {
            visitor: super::browse::caller(&parts.headers, peer),
        })
    }
}
impl Reader {
    pub fn ticket(&self) -> Option<crate::movies::Ticket> {
        self.may_ask("queue")
            .then_some(crate::movies::Ticket::Receipt)
    }

    /// Whether this read may ask a provider for what is missing. A caller
    /// without an identity may do as much as a visitor of the website.
    pub fn may_ask(&self, action: &'static str) -> bool {
        super::browse::visitor_may(&self.visitor, action)
    }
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
