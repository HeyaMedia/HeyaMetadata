//! Per-address request and queue limits, kept strictly in memory (bounded and
//! short-lived, IPv6 grouped by /64, never written to the database).
use axum::{
    extract::{ConnectInfo, Request},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use lru::LruCache;
use sqlx::{PgConnection, PgPool};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    num::NonZeroUsize,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Lookups that may wait on providers: one address's, and everything together.
pub(crate) const CLIENT_QUEUE: i64 = 100;
pub(crate) const ALL_QUEUE: i64 = 500;
/// Places that a caller always has, however many others there are.
const CLIENT_LEAST: i64 = 5;
/// Lookups of one address, and of all, that wait for a slow store without
/// taking one of these places. Beyond this they count like any other.
const CLIENT_SLOW: i64 = 1_000;
const ALL_SLOW: i64 = 5_000;
/// Requests one address may have in progress at once.
pub(crate) const CLIENT_REQUESTS: u32 = 64;
/// Requests one address may start in a minute.
const CLIENT_MINUTE: u32 = 12_000;
/// Bounded in-memory tracking of pending lookups per address; gone after
/// five minutes and never written down.
const ADDRESS_CAP: usize = 16_384;
const PENDING_TTL: Duration = Duration::from_secs(5 * 60);

/// The minute, and what each caller started in it.
static MINUTE: LazyLock<Mutex<(u64, HashMap<u64, u32>)>> = LazyLock::new(Default::default);

fn seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Callers with fewer requests than this are forgotten when there are too many
/// to remember. They were far from the limit, and a new caller is let in.
const FEW: u32 = 60;

fn make_room(callers: &mut HashMap<u64, u32>, key: u64) -> Result<(), u64> {
    if callers.len() >= ADDRESS_CAP && !callers.contains_key(&key) {
        callers.retain(|_, n| *n >= FEW);
        if callers.len() >= ADDRESS_CAP {
            return Err(60 - seconds() % 60);
        }
    }
    Ok(())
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
    make_room(&mut minute.1, key)?;
    let n = minute.1.entry(key).or_default();
    if *n >= CLIENT_MINUTE {
        return Err(60 - now % 60);
    }
    *n += 1;
    Ok(())
}

/// Requests in progress, by caller key.
static OPEN: LazyLock<Mutex<HashMap<u64, u32>>> = LazyLock::new(Default::default);

/// Count only the peer, or a verified proxy's address. A header or token
/// chosen by the caller must never buy more places.
fn key(headers: &HeaderMap, peer: Option<IpAddr>) -> u64 {
    use std::hash::BuildHasher;
    static HASH: LazyLock<std::hash::RandomState> = LazyLock::new(Default::default);
    HASH.hash_one(crate::http::browse::caller(headers, peer))
}

tokio::task_local! {
    static ASKING: u64;
}

/// Requests in progress of whoever sent this one.
pub(crate) fn requests_open() -> u32 {
    ASKING
        .try_with(|key| OPEN.lock().ok().and_then(|open| open.get(key).copied()))
        .ok()
        .flatten()
        .unwrap_or(0)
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

/// Count this request among the caller's open ones, unless it has too many.
fn take(key: u64) -> Option<(Place, u32)> {
    let mut open = OPEN.lock().ok()?;
    if open.len() >= ADDRESS_CAP && !open.contains_key(&key) {
        return None;
    }
    let n = open.entry(key).or_default();
    if *n >= CLIENT_REQUESTS {
        return None;
    }
    *n += 1;
    Some((Place(key), CLIENT_REQUESTS - *n))
}

/// Pictures come by the dozen with one page, and a check of the service must
/// always get through.
fn free(path: &str) -> bool {
    path.starts_with("/images/") || path.starts_with("/health/")
}

pub(crate) async fn gate(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if free(path) {
        return next.run(request).await;
    }
    let api = path.starts_with("/v1/");
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip());
    let key = key(request.headers(), peer);
    let refuse = |seconds: u64| {
        let mut response = crate::http::too_many_requests().into_response();
        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, seconds.into());
        response
    };
    if !api {
        // A page reads the same database as the API. It has the same places.
        return match take(key) {
            Some(_place) => next.run(request).await,
            None => refuse(1),
        };
    }
    let (mut response, remaining) = match (started(key), take(key)) {
        (Err(seconds), _) => (refuse(seconds), 0),
        (Ok(()), Some((_place, remaining))) => {
            (ASKING.scope(key, next.run(request)).await, remaining)
        }
        (Ok(()), None) => (refuse(1), 0),
    };
    let headers = response.headers_mut();
    headers.insert("heya-request-limit", CLIENT_REQUESTS.into());
    headers.insert("heya-requests-remaining", remaining.into());
    response
}

// One entry per receipt, independent of how many addresses have asked.
// Keep the original turn when another request joins the same lookup.
type Pending = LruCache<Uuid, (u64, Instant)>;
static PENDING: LazyLock<Mutex<Pending>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(ADDRESS_CAP).unwrap())));

fn pending() -> std::sync::MutexGuard<'static, Pending> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn remember_pending(id: Uuid) {
    if !id.is_nil()
        && let Ok(address) = ASKING.try_with(|key| *key)
    {
        let mut map = pending();
        if !map.contains(&id) {
            map.put(id, (address, Instant::now()));
        }
    }
}

pub(crate) fn address(id: Uuid) -> Option<u64> {
    pending()
        .peek(&id)
        .filter(|(_, at)| at.elapsed() < PENDING_TTL)
        .map(|p| p.0)
}

fn expire(cache: &mut Pending, now: Instant) {
    while cache
        .peek_lru()
        .is_some_and(|(_, (_, at))| now.saturating_duration_since(*at) >= PENDING_TTL)
    {
        cache.pop_lru();
    }
}

pub(crate) async fn forget() {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        expire(&mut pending(), Instant::now());
        if let Ok(mut minute) = MINUTE.lock()
            && minute.0 != seconds() / 60
        {
            minute.1.clear();
        }
        crate::http::browse::forget_visitors();
    }
}

/// Open lookups: total pending across the service, and those queued by this
/// caller's network address in memory.
pub(crate) async fn open(conn: &mut PgConnection) -> sqlx::Result<(i64, i64)> {
    // Fetch only public queue state. Even a database statement log must
    // never contain a list of the questions from one address.
    let waiting: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT l.id, EXISTS(
            SELECT FROM lookup_sections w JOIN sources s ON s.id=w.source_id
            JOIN providers p ON p.provider=s.provider
            WHERE w.lookup_id=l.id AND s.state IN ('waiting','running')
              AND p.interval_ms>=2000)
         FROM lookups l WHERE l.state='pending'",
    )
    .fetch_all(conn)
    .await?;
    let key = ASKING.try_with(|key| *key).ok();
    let map = pending();
    let (mut all, mut own) = ([0_i64; 2], [0_i64; 2]);
    for (id, slow) in waiting {
        let lane = usize::from(slow);
        all[lane] += 1;
        if map
            .peek(&id)
            .is_some_and(|(address, at)| Some(*address) == key && at.elapsed() < PENDING_TTL)
        {
            own[lane] += 1;
        }
    }
    Ok((
        all[0] + (all[1] - ALL_SLOW).max(0),
        own[0] + (own[1] - CLIENT_SLOW).max(0),
    ))
}

/// Whether there is no place for one more lookup.
pub(crate) fn full((all, own): (i64, i64)) -> bool {
    own >= CLIENT_QUEUE || all >= ALL_QUEUE && own >= CLIENT_LEAST
}

/// The queue places this caller's lookups use and may use.
pub(crate) async fn queue(pool: &PgPool) -> anyhow::Result<(u32, u32)> {
    let (all, own) = open(&mut *pool.acquire().await?).await?;
    let room = (CLIENT_QUEUE - own)
        .min((ALL_QUEUE - all).max(CLIENT_LEAST - own))
        .max(0);
    Ok((u32::try_from(own)?, u32::try_from(own + room)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_visitor_has_only_so_many_pages_open() {
        use axum::{Router, body::Body, middleware, routing::get};
        use tower::ServiceExt;
        let app = Router::new()
            .route("/catalog", get(std::future::pending::<&str>))
            .route("/images/v1/a.webp", get(async || "a picture"))
            .layer(middleware::from_fn(gate));
        let ask = |path: &str, visitor: &str| {
            let mut request = Request::builder()
                .uri(path)
                .header("x-forwarded-for", visitor)
                .body(Body::empty())
                .unwrap();
            let proxy = SocketAddr::from(([10, 0, 0, 1], 1));
            request.extensions_mut().insert(ConnectInfo(proxy));
            app.clone().oneshot(request)
        };
        let soon = Duration::from_millis(200);
        let mut open = tokio::task::JoinSet::new();
        for _ in 0..CLIENT_REQUESTS {
            open.spawn(ask("/catalog", "203.0.113.61"));
        }
        tokio::time::sleep(soon).await;
        let one_more = ask("/catalog", "203.0.113.61").await.unwrap();
        assert_eq!(one_more.status(), StatusCode::TOO_MANY_REQUESTS);
        let picture = ask("/images/v1/a.webp", "203.0.113.61").await.unwrap();
        assert_eq!(picture.status(), StatusCode::OK);
        // Another visitor is let in, and waits for the page.
        let other = tokio::time::timeout(soon, ask("/catalog", "203.0.113.62")).await;
        assert!(other.is_err());
        open.shutdown().await;
    }

    #[test]
    fn many_addresses_with_few_requests_keep_nobody_out() {
        let mut callers: HashMap<u64, u32> = (0..ADDRESS_CAP as u64).map(|n| (n, 1)).collect();
        callers.insert(7, CLIENT_MINUTE);
        assert!(make_room(&mut callers, 7).is_ok());
        assert_eq!(callers.len(), ADDRESS_CAP);
        assert!(make_room(&mut callers, u64::MAX).is_ok());
        // Whoever asked much is still counted.
        assert_eq!(callers, HashMap::from([(7, CLIENT_MINUTE)]));
    }

    #[test]
    fn pending_lookups_are_bounded_per_address_and_expire_in_memory() {
        let mut cache = Pending::new(NonZeroUsize::new(64).unwrap());
        let start = Instant::now();
        for _ in 0..100 {
            cache.put(Uuid::new_v4(), (42, start));
        }
        assert_eq!(cache.len(), 64);
        expire(&mut cache, start + PENDING_TTL);
        assert!(cache.is_empty());
    }
}
