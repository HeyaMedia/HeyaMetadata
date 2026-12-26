//! The read side of the MusicBrainz web service, `/ws/2`, from our own copy.
//! It has a port of its own that is off unless asked for, because its clients
//! cannot sign in. JSON only.
mod find;
mod query;
mod read;

use super::pg::Mirror;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Requests at work at the same time. Each needs one connection.
pub(crate) const AT_ONCE: u32 = 4;
/// How long one more waits for its turn.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Failure {
    status: StatusCode,
    text: String,
}

impl Failure {
    fn bad(text: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            text: text.into(),
        }
    }
    fn missing() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            text: "Not Found".into(),
        }
    }
    fn busy() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            text: "The server is busy. Please try again.".into(),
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
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            return (self.status, [(header::RETRY_AFTER, "2")], body).into_response();
        }
        (self.status, body).into_response()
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

impl Api {
    async fn answer(&self, kind: &str, id: Option<&str>, asked: &Asked) -> Result<Value, Failure> {
        if asked.get("fmt").is_some_and(|format| format != "json") {
            return Err(Failure::bad("only fmt=json is supported"));
        }
        if !KINDS.contains(&kind) && !(kind == "isrc" && id.is_some()) {
            return Err(Failure::missing());
        }
        let Ok(Ok(_turn)) = tokio::time::timeout(PATIENCE, self.turns.acquire()).await else {
            return Err(Failure::busy());
        };
        let Some(mirror) = Mirror::published(&self.pool).await? else {
            return Err(Failure::busy());
        };
        let inc = asked.get("inc").map_or("", String::as_str);
        if let Some(id) = id {
            if kind == "isrc" {
                return mirror
                    .answer_isrc(id, &Inc::read("recording", false, inc)?)
                    .await;
            }
            let id: Uuid = id.parse().map_err(|_| Failure::bad("Invalid mbid."))?;
            return mirror
                .answer_lookup(kind, id, &Inc::read(kind, false, inc)?)
                .await;
        }
        let limit = number(asked, "limit", 25)?.clamp(1, 100);
        let offset = number(asked, "offset", 0)?;
        if let Some(query) = asked.get("query") {
            return mirror.answer_search(kind, query, limit, offset).await;
        }
        mirror
            .answer_browse(kind, asked, &Inc::read(kind, true, inc)?, limit, offset)
            .await
    }
}

async fn list(
    State(api): State<Api>,
    Path(kind): Path<String>,
    Query(asked): Query<Asked>,
) -> Result<Json<Value>, Failure> {
    Ok(Json(api.answer(&kind, None, &asked).await?))
}

async fn one(
    State(api): State<Api>,
    Path((kind, id)): Path<(String, String)>,
    Query(asked): Query<Asked>,
) -> Result<Json<Value>, Failure> {
    Ok(Json(api.answer(&kind, Some(&id), &asked).await?))
}

/// Nothing but `/ws/2`. The pool only reads and ends long statements.
pub(crate) fn router(pool: PgPool) -> Router {
    Router::new()
        .route("/ws/2/{kind}", get(list))
        .route("/ws/2/{kind}/", get(list))
        .route("/ws/2/{kind}/{id}", get(one))
        .fallback(async || Failure::missing())
        .with_state(Api {
            pool,
            turns: Arc::new(Semaphore::new(AT_ONCE as usize)),
        })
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
