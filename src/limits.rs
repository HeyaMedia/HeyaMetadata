//! What one installation may ask of the service. Clients read these limits
//! and pace themselves, so a refusal is an exception.
use axum::{
    extract::Request,
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqlx::{PgConnection, PgPool};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
};
use uuid::Uuid;

/// Lookups that may wait on providers: one client's, and everything together.
pub(crate) const CLIENT_QUEUE: i64 = 100;
pub(crate) const ALL_QUEUE: i64 = 500;
/// Lookups of one client, and of all, that wait for a slow store without
/// taking one of these places. The other providers would stand still behind
/// them. Beyond this they count like any other.
const CLIENT_SLOW: i64 = 1_000;
const ALL_SLOW: i64 = 5_000;
/// Requests one client may have in progress at once. Most only read what is
/// here already. What asks a provider is held back by the queue instead.
pub(crate) const CLIENT_REQUESTS: u32 = 64;

/// Requests one client may start in a minute. A media server that imports a
/// library stays below this, and one that is idle asks once a minute what changed.
const CLIENT_MINUTE: u32 = 12_000;

/// The minute, and what each client started in it.
static MINUTE: LazyLock<Mutex<(u64, HashMap<u64, u32>)>> = LazyLock::new(Default::default);

fn seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Count a started request. After too many it gives the seconds to wait.
fn started(key: u64) -> Result<(), u64> {
    let now = seconds();
    let Ok(mut minute) = MINUTE.lock() else {
        return Ok(());
    };
    if minute.0 != now / 60 {
        *minute = (now / 60, HashMap::new());
    }
    let n = minute.1.entry(key).or_default();
    if *n >= CLIENT_MINUTE {
        return Err(60 - now % 60);
    }
    *n += 1;
    Ok(())
}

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
    let refuse = |seconds: u64| {
        let mut response = crate::http::too_many_requests().into_response();
        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, seconds.into());
        response
    };
    let (mut response, remaining) = match (started(key), take(key)) {
        (Err(seconds), _) => (refuse(seconds), 0),
        (Ok(()), Some((_place, remaining))) => (next.run(request).await, remaining),
        (Ok(()), None) => (refuse(1), 0),
    };
    let headers = response.headers_mut();
    headers.insert("heya-request-limit", CLIENT_REQUESTS.into());
    headers.insert("heya-requests-remaining", remaining.into());
    response
}

/// Open lookups: all of them, and this client's. Those that only wait for a
/// provider that starts less than one request every two seconds are left out.
pub(crate) async fn open(conn: &mut PgConnection, client: Uuid) -> sqlx::Result<(i64, i64)> {
    // The pending lookups are few: these limits hold them down.
    sqlx::query_as(
        "WITH waiting AS (
             SELECT l.client_id=$1 AS own,EXISTS(
                 SELECT FROM lookup_sections w JOIN sources s ON s.id=w.source_id
                 JOIN providers p ON p.provider=s.provider
                 WHERE w.lookup_id=l.id AND s.state IN ('waiting','running')
                   AND p.interval_ms>=2000) AS slow
             FROM lookups l WHERE l.state='pending'),
         counted AS (
             SELECT count(*) FILTER (WHERE NOT slow) AS quick,
                    count(*) FILTER (WHERE slow) AS slow,
                    count(*) FILTER (WHERE own AND NOT slow) AS own_quick,
                    count(*) FILTER (WHERE own AND slow) AS own_slow
             FROM waiting)
         SELECT quick+greatest(slow-$2,0),own_quick+greatest(own_slow-$3,0) FROM counted",
    )
    .bind(client)
    .bind(ALL_SLOW)
    .bind(CLIENT_SLOW)
    .fetch_one(conn)
    .await
}

/// The queue places a client's lookups use and may use.
pub(crate) async fn queue(pool: &PgPool, client: Uuid) -> anyhow::Result<(u32, u32)> {
    let (all, own) = open(&mut *pool.acquire().await?, client).await?;
    let room = (CLIENT_QUEUE - own).min(ALL_QUEUE - all).max(0);
    Ok((u32::try_from(own)?, u32::try_from(own + room)?))
}
