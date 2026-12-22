//! What one installation may ask of the service. Clients read these limits
//! and pace themselves, so a refusal is an exception.
use axum::{
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
};
use uuid::Uuid;

/// Requests that may wait on providers: those one client's lookups wait for,
/// the follow-up work it caused, and everything together.
pub(crate) const CLIENT_QUEUE: i64 = 100;
pub(crate) const CLIENT_FOLLOW_UPS: i64 = 40;
pub(crate) const ALL_QUEUE: i64 = 500;
/// Requests one client may have in progress at once. A lookup is mostly
/// database round trips, and they slow each other down well before this.
pub(crate) const CLIENT_REQUESTS: u32 = 24;

/// Requests in progress, by a digest of the bearer token.
static OPEN: LazyLock<Mutex<HashMap<u64, u32>>> = LazyLock::new(Default::default);

fn key(headers: &HeaderMap) -> Option<u64> {
    let mut hash = DefaultHasher::new();
    headers
        .get(header::AUTHORIZATION)?
        .as_bytes()
        .hash(&mut hash);
    Some(hash.finish())
}

pub(crate) fn requests_open(headers: &HeaderMap) -> u32 {
    key(headers).map_or(0, |key| {
        OPEN.lock()
            .ok()
            .and_then(|open| open.get(&key).copied())
            .unwrap_or(0)
    })
}

struct Place(u64);

impl Drop for Place {
    fn drop(&mut self) {
        if let Ok(mut open) = OPEN.lock()
            && let Some(n) = open.get_mut(&self.0)
        {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.0);
            }
        }
    }
}

/// Count this request among the client's open ones, unless it has too many.
fn take(key: u64) -> Option<(Place, u32)> {
    let mut open = OPEN.lock().ok()?;
    let n = open.entry(key).or_default();
    if *n >= CLIENT_REQUESTS {
        return None;
    }
    *n += 1;
    Some((Place(key), CLIENT_REQUESTS - *n))
}

pub(crate) async fn gate(request: Request, next: Next) -> Response {
    let Some(key) = key(request.headers()).filter(|_| request.uri().path().starts_with("/v1/"))
    else {
        return next.run(request).await;
    };
    let (mut response, remaining) = match take(key) {
        Some((_place, remaining)) => (next.run(request).await, remaining),
        None => {
            let mut response = crate::http::too_many_requests().into_response();
            *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            (response, 0)
        }
    };
    let headers = response.headers_mut();
    headers.insert("heya-request-limit", CLIENT_REQUESTS.into());
    headers.insert("heya-requests-remaining", remaining.into());
    response
}

/// What `reserve` counts before a new request: all outstanding work, the
/// sources this client's open lookups wait for, and the rest it asked for.
pub(crate) const OUTSTANDING: &str = "
    SELECT (SELECT count(*) FROM source_record WHERE state IN ('queued','running')),
      (SELECT count(DISTINCT r.generation) FROM lookup_request r
         JOIN source_record s ON s.generation=r.generation AND s.state IN ('queued','running')
       WHERE r.client_id=$1 AND r.outcome IS NULL),
      (SELECT count(*) FROM source_record s WHERE s.requested_by=$1 AND s.state IN ('queued','running')
         AND NOT EXISTS (SELECT FROM lookup_request r
           WHERE r.generation=s.generation AND r.outcome IS NULL AND r.client_id=$1))";

/// The queue places a client's lookups use and may use.
pub(crate) async fn queue(pool: &PgPool, client: Uuid) -> anyhow::Result<(u32, u32)> {
    let (all, open, _): (i64, i64, i64) = sqlx::query_as(OUTSTANDING)
        .bind(client)
        .fetch_one(pool)
        .await?;
    let room = (CLIENT_QUEUE - open).min(ALL_QUEUE - all).max(0);
    Ok((u32::try_from(open)?, u32::try_from(open + room)?))
}
