//! HTTP behaviour shared by the catalog and legacy movie routes.
use super::{ApiError, Problem};
use crate::clients;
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

/// Some of what this answers belongs to one installation. The rest is for
/// everybody.
pub(super) fn optional<'a>(
    tag: &'static str,
    mut op: aide::transform::TransformOperation<'a>,
) -> aide::transform::TransformOperation<'a> {
    op = authenticated(tag, op);
    op.inner_mut().security.push(Default::default());
    op
}

/// The token of a request, if it has one.
fn token(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

/// Whoever reads what is open. The nil ID stands for a caller that did not say
/// which installation it is.
pub(super) struct Reader {
    pub actor: Uuid,
    visitor: String,
}
impl OperationInput for Reader {}
impl FromRequestParts<PgPool> for Reader {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, ApiError> {
        let actor = match token(&parts.headers) {
            Some(token) => clients::identify(pool, token)
                .await
                .map_err(ApiError::unavailable)?,
            None => None,
        };
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip());
        Ok(Self {
            actor: actor.unwrap_or_default(),
            visitor: super::browse::caller(&parts.headers, peer),
        })
    }
}
impl Reader {
    /// Whether this read may ask a provider for what is missing. A caller
    /// without an identity may do as much as a visitor of the website.
    pub fn may_ask(&self, action: &'static str) -> bool {
        !self.actor.is_nil() || super::browse::visitor_may(&self.visitor, action)
    }

    /// The installation, for what belongs to one.
    pub fn installation(&self) -> Result<Uuid, ApiError> {
        if self.actor.is_nil() {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        Ok(self.actor)
    }
}

/// The installation that asks for what belongs to it.
pub(super) struct Actor(pub Uuid);
impl OperationInput for Actor {}
impl FromRequestParts<PgPool> for Actor {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, ApiError> {
        let unauthorized = || ApiError::new(StatusCode::UNAUTHORIZED, "invalid_token");
        let token = token(&parts.headers).ok_or_else(unauthorized)?;
        let client = clients::identify(pool, token)
            .await
            .map_err(ApiError::unavailable)?
            .ok_or_else(unauthorized)?;
        Ok(Self(client))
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
