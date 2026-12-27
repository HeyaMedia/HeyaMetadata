//! The read side of the MusicBrainz web service, `/ws/2`, from our own copy.
//! Its clients cannot sign in, so it is off unless asked for: on a port of its
//! own for a trusted network, and at the ordinary address for everybody. JSON
//! only, whatever `Accept` says, so that a cache cannot mix up two formats.
mod find;
mod query;
mod read;

use super::pg::Mirror;
use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequestParts, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header, request::Parts},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Requests at work at the same time. Each needs one connection.
const AT_ONCE: u32 = 4;
/// One more than that, so that the question which packet our copy holds, which
/// the website shares, never waits behind the searches.
pub(crate) const CONNECTIONS: u32 = AT_ONCE + 1;
/// How long one more waits for its turn.
const PATIENCE: Duration = Duration::from_secs(5);
/// The same for the public, where others wait behind it.
const PUBLIC_PATIENCE: Duration = Duration::from_secs(1);
/// Requests that one visitor may have at work, so that nobody takes all places.
const EACH: u32 = 2;
/// No sensible query is longer.
const LONGEST: usize = 8_000;

/// How long an answer holds: for the client, and for the proxy in front of us.
/// `s-maxage` would switch off the two stale rules there.
pub(crate) type Keep = [(&'static str, &'static str); 2];
const fn keep(client: &'static str, edge: &'static str) -> Keep {
    [("cache-control", client), ("cdn-cache-control", edge)]
}
/// A new packet comes every hour.
pub(crate) const WHOLE: Keep = keep(
    "public, max-age=300, stale-while-revalidate=86400",
    "public, max-age=3600, stale-while-revalidate=86400, stale-if-error=86400",
);
/// The same while what changes is flushed at the edge.
pub(crate) const HELD: Keep = keep(
    "public, max-age=300, stale-while-revalidate=86400",
    "public, max-age=31536000, stale-while-revalidate=86400, stale-if-error=604800",
);
/// A search that was cut short can find more the next time, and the next
/// packet can bring what is missing.
pub(crate) const SHORT: Keep = keep("public, max-age=60", "public, max-age=300");
/// A request that cannot be understood stays so until the next release.
const WRONG: Keep = keep("public, max-age=300", "public, max-age=300");
const NEVER: Keep = keep("private, no-store", "no-store");

#[derive(Debug)]
struct Failure {
    status: StatusCode,
    text: String,
    /// Seconds after which it is worth asking again.
    wait: u64,
}

impl Failure {
    fn bad(text: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            text: text.into(),
            wait: 0,
        }
    }
    fn missing() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            text: "Not Found".into(),
            wait: 0,
        }
    }
    fn busy() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            text: "The server is busy. Please try again.".into(),
            wait: 2,
        }
    }
    fn too_many(wait: u64) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            text: "Your requests are exceeding the allowable rate limit.".into(),
            wait,
        }
    }
}

/// Whether the time limit of a statement ended it.
fn out_of_time(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "57014")
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        if out_of_time(&error) || matches!(error, sqlx::Error::PoolTimedOut) {
            return Self::busy();
        }
        tracing::error!(%error, "could not answer a MusicBrainz request");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            text: "Internal error".into(),
            wait: 0,
        }
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<sqlx::Error>() {
            Ok(error) => error.into(),
            Err(error) => sqlx::Error::Decode(error.into()).into(),
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": self.text,
            "help": "For usage, please see: https://musicbrainz.org/development/mmd",
        }));
        let kept = match self.status {
            StatusCode::NOT_FOUND => SHORT,
            StatusCode::BAD_REQUEST => WRONG,
            _ => NEVER,
        };
        let mut answer = (self.status, kept, body).into_response();
        if self.wait > 0 {
            answer
                .headers_mut()
                .insert(header::RETRY_AFTER, self.wait.into());
        }
        answer
    }
}

/// What a request wants beside the records themselves.
#[derive(Clone, Default)]
struct Inc(HashSet<String>);

const LINKED: &[&str] = &[
    "area",
    "artist",
    "event",
    "instrument",
    "label",
    "place",
    "recording",
    "release",
    "release-group",
    "series",
    "url",
    "work",
];

impl Inc {
    fn of(names: &[&str]) -> Self {
        Self(names.iter().map(|&name| name.to_owned()).collect())
    }

    fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    /// The kinds whose relationships are wanted.
    fn linked(&self) -> Vec<&str> {
        self.0
            .iter()
            .filter_map(|name| name.strip_suffix("-rels"))
            .collect()
    }

    /// For records inside a record: without what only the outer one shows.
    fn nested(&self) -> Self {
        let keep = [
            "artist-credits",
            "discids",
            "isrcs",
            "labels",
            "media",
            "recordings",
            "release-groups",
        ];
        Self(
            self.0
                .iter()
                .filter(|name| keep.contains(&name.as_str()))
                .cloned()
                .collect(),
        )
    }

    fn read(kind: &str, browse: bool, text: &str) -> Result<Self, Failure> {
        let own: &[&str] = match (kind, browse) {
            ("artist", _) => &[
                "recordings",
                "releases",
                "release-groups",
                "media",
                "discids",
                "isrcs",
                "artist-credits",
            ],
            ("label", _) => &["releases", "media", "discids", "artist-credits"],
            ("release", _) => &[
                "labels",
                "recordings",
                "release-groups",
                "media",
                "discids",
                "isrcs",
                "artist-credits",
            ],
            ("release-group", false) => &["releases", "media", "discids", "artist-credits"],
            ("recording", false) => &[
                "releases",
                "release-groups",
                "media",
                "discids",
                "isrcs",
                "artist-credits",
            ],
            ("recording", true) => &["isrcs", "artist-credits"],
            _ => &["artist-credits"],
        };
        let mut inc = Self::default();
        for name in text.split(['+', ' ']).filter(|name| !name.is_empty()) {
            let name = if name == "artists" {
                "artist-credits"
            } else {
                name
            };
            let known = own.contains(&name)
                || ["aliases", "annotation", "tags", "genres", "ratings"].contains(&name)
                || name
                    .strip_suffix("-rels")
                    .is_some_and(|kind| LINKED.contains(&kind));
            if !known {
                return Err(Failure::bad(format!(
                    "{name} is not a valid inc parameter for the {kind} resource."
                )));
            }
            inc.0.insert(name.into());
        }
        Ok(inc)
    }
}

/// Leave out what has no value, as the search server does.
fn compact(value: &mut Value) {
    let blank = |value: &Value| match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(list) => list.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    match value {
        Value::Object(map) => {
            map.values_mut().for_each(compact);
            map.retain(|_, value| !blank(value));
        }
        Value::Array(list) => list.iter_mut().for_each(compact),
        _ => {}
    }
}

#[derive(Clone)]
struct Api {
    pool: PgPool,
    turns: Arc<Semaphore>,
    /// Requests at work by visitor. None on the port in the trusted network.
    visitors: Option<Arc<Mutex<HashMap<String, u32>>>>,
}

/// One of the requests that a visitor may have at work.
struct Place(Arc<Mutex<HashMap<String, u32>>>, String);

impl Place {
    fn take(open: &Arc<Mutex<HashMap<String, u32>>>, visitor: &str) -> Option<Self> {
        let mut all = open.lock().unwrap_or_else(PoisonError::into_inner);
        let own = all.entry(visitor.to_owned()).or_default();
        if *own >= EACH {
            return None;
        }
        *own += 1;
        Some(Self(open.clone(), visitor.to_owned()))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = all.get_mut(&self.1) {
            *own -= 1;
            if *own == 0 {
                all.remove(&self.1);
            }
        }
    }
}

struct Peer(Option<IpAddr>);
impl<S: Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        Ok(Self(peer.map(|peer| peer.0.ip())))
    }
}

type Asked = HashMap<String, String>;

fn number(asked: &Asked, name: &str, or: i64) -> Result<i64, Failure> {
    let Some(text) = asked.get(name) else {
        return Ok(or);
    };
    text.parse::<u32>()
        .map(i64::from)
        .map_err(|_| Failure::bad(format!("{name} takes a number")))
}

const KINDS: &[&str] = &["artist", "label", "recording", "release", "release-group"];

/// Tags, genres, ratings and annotations are not in the public domain as the
/// rest of MusicBrainz is.
fn licensed(asked: &Asked) -> bool {
    let inc = asked.get("inc").map_or("", String::as_str);
    asked.contains_key("query")
        || inc
            .split(['+', ' '])
            .any(|name| ["annotation", "genres", "ratings", "tags"].contains(&name))
}
const LICENSE: &str = r#"<https://creativecommons.org/licenses/by-nc-sa/3.0/>; rel="license""#;

/// The same request gives the same answer until the copy or the program
/// changes, so the tag needs no answer.
fn tag(kind: &str, id: Option<&str>, asked: &Asked, version: u64) -> String {
    let asked: BTreeMap<_, _> = asked.iter().collect();
    let all = json!([kind, id, asked, version, crate::VERSION]).to_string();
    let digest = <sha2::Sha256 as sha2::Digest>::digest(all);
    format!("W/\"{}\"", hex::encode(&digest[..12]))
}

impl Api {
    async fn respond(
        &self,
        kind: &str,
        id: Option<&str>,
        asked: &Asked,
        uri: &Uri,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Response {
        let mut answer = match self.answer(kind, id, asked, uri, headers, peer).await {
            Ok(answer) => answer,
            Err(failure) => failure.into_response(),
        };
        let out = answer.headers_mut();
        out.insert("x-robots-tag", HeaderValue::from_static("noindex"));
        if licensed(asked) {
            out.insert(header::LINK, HeaderValue::from_static(LICENSE));
        }
        answer
    }

    async fn answer(
        &self,
        kind: &str,
        id: Option<&str>,
        asked: &Asked,
        uri: &Uri,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<Response, Failure> {
        if asked.get("fmt").is_some_and(|format| format != "json") {
            return Err(Failure::bad("only fmt=json is supported"));
        }
        if !KINDS.contains(&kind) && !(kind == "isrc" && id.is_some()) {
            return Err(Failure::missing());
        }
        if asked.values().any(|text| text.len() > LONGEST) {
            return Err(Failure::bad("the request is too long"));
        }
        let mirror = tokio::time::timeout(PATIENCE, Mirror::published(&self.pool))
            .await
            .map_err(|_| Failure::busy())??
            .ok_or_else(Failure::busy)?;
        let tag = tag(kind, id, asked, mirror.version);
        let kept = ([(header::ETAG, tag.as_str())], WHOLE);
        if crate::http::matches_tag(headers, &tag) {
            return Ok((StatusCode::NOT_MODIFIED, kept).into_response());
        }
        let _place = match &self.visitors {
            None => None,
            Some(open) => {
                let caller = crate::http::browse::caller(headers, peer);
                let search = asked.contains_key("query");
                crate::http::browse::may_ask_musicbrainz(&caller, search)
                    .map_err(Failure::too_many)?;
                Some(Place::take(open, &caller).ok_or_else(|| Failure::too_many(1))?)
            }
        };
        let patience = if self.visitors.is_some() {
            PUBLIC_PATIENCE
        } else {
            PATIENCE
        };
        let Ok(Ok(_turn)) = tokio::time::timeout(patience, self.turns.acquire()).await else {
            return Err(Failure::busy());
        };
        let (body, cut) = read(&mirror, kind, id, asked).await?;
        if cut {
            return Ok((SHORT, Json(body)).into_response());
        }
        let body = body.to_string();
        // Another record can come to belong into a search, or have the ISRC.
        let tied = self.visitors.is_some() && kind != "isrc" && !asked.contains_key("query");
        let address = uri
            .path_and_query()
            .map(|at| crate::http::public_address(at.as_str()));
        let held = match address.filter(|_| tied) {
            Some(address) => crate::edge::note(&address, body.as_bytes(), false).await,
            None => false,
        };
        let kept = (kept.0, if held { HELD } else { WHOLE });
        let json = [(header::CONTENT_TYPE, "application/json")];
        Ok((kept, json, body).into_response())
    }
}

/// The answer, and whether it was cut short.
async fn read(
    mirror: &Mirror,
    kind: &str,
    id: Option<&str>,
    asked: &Asked,
) -> Result<(Value, bool), Failure> {
    let inc = asked.get("inc").map_or("", String::as_str);
    if let Some(id) = id {
        let body = if kind == "isrc" {
            mirror
                .answer_isrc(id, &Inc::read("recording", false, inc)?)
                .await?
        } else {
            let id: Uuid = id.parse().map_err(|_| Failure::bad("Invalid mbid."))?;
            mirror
                .answer_lookup(kind, id, &Inc::read(kind, false, inc)?)
                .await?
        };
        return Ok((body, false));
    }
    let limit = number(asked, "limit", 25)?.clamp(1, 100);
    let offset = number(asked, "offset", 0)?;
    if let Some(query) = asked.get("query") {
        return mirror.answer_search(kind, query, limit, offset).await;
    }
    let body = mirror
        .answer_browse(kind, asked, &Inc::read(kind, true, inc)?, limit, offset)
        .await?;
    Ok((body, false))
}

async fn list(
    State(api): State<Api>,
    Path(kind): Path<String>,
    Query(asked): Query<Asked>,
    uri: Uri,
    Peer(peer): Peer,
    headers: HeaderMap,
) -> Response {
    api.respond(&kind, None, &asked, &uri, &headers, peer).await
}

async fn one(
    State(api): State<Api>,
    Path((kind, id)): Path<(String, String)>,
    Query(asked): Query<Asked>,
    uri: Uri,
    Peer(peer): Peer,
    headers: HeaderMap,
) -> Response {
    api.respond(&kind, Some(&id), &asked, &uri, &headers, peer)
        .await
}

fn routes(pool: PgPool, visitors: Option<Arc<Mutex<HashMap<String, u32>>>>) -> Router {
    Router::new()
        .route("/ws/2/{kind}", get(list))
        .route("/ws/2/{kind}/", get(list))
        .route("/ws/2/{kind}/{id}", get(one))
        .with_state(Api {
            pool,
            turns: Arc::new(Semaphore::new(AT_ONCE as usize)),
            visitors,
        })
}

/// Nothing but `/ws/2`, for a trusted network. The pool only reads and ends
/// long statements.
pub(crate) fn router(pool: PgPool) -> Router {
    routes(pool, None)
        .fallback(async || Failure::missing())
        .layer(crate::http::compression())
}

/// The same for everybody, with an allowance for each visitor.
pub(crate) fn public(pool: PgPool) -> Router {
    routes(pool, Some(Arc::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_inc_is_refused() {
        let inc = Inc::read(
            "release",
            false,
            "recordings+artist-credits artists+url-rels",
        )
        .unwrap();
        assert!(inc.has("recordings") && inc.has("artist-credits"));
        assert_eq!(inc.linked(), ["url"]);
        assert!(!inc.nested().has("url-rels"));
        for (kind, browse, text) in [
            ("recording", true, "releases"),
            ("artist", false, "nonsense"),
            ("artist", false, "nonsense-rels"),
        ] {
            assert!(Inc::read(kind, browse, text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_hit_leaves_out_what_has_no_value() {
        let mut doc =
            json!({"id":"a","type":null,"tags":[],"area":{"name":""},"n":0,"video":false});
        compact(&mut doc);
        assert_eq!(doc, json!({"id":"a","n":0,"video":false}));
    }
}
