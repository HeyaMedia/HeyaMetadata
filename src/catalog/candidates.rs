use super::{
    lookup::{self, Decision},
    model::Claims,
    screen::{list, text},
};
use crate::movies::SourceKey;
use anyhow::Result;
use heya_metadata_api::{FingerprintRecording, StoreRecording};
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub kind: String,
    pub ids: Claims,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    /// Fingerprint evidence, saved with the choice so receipts can replay it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<FingerprintRecording>,
    /// Artist credit and length of a music result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Set on candidates that a store search found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreRecording>,
    /// The only song that agrees with the request. It needs no selection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bind: bool,
}

impl Choice {
    /// Drop everything that can be read again by the identity.
    pub(crate) fn keep_identity(&mut self) {
        self.title.clear();
        self.date = None;
        self.artist = None;
        self.duration_ms = None;
    }
}

#[derive(Serialize, Deserialize)]
pub struct Query {
    pub query: String,
    pub year: Option<i32>,
    pub imdb: bool,
    /// Artist of an album search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Recording evidence for the store fallback. MusicBrainz never receives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<super::store_search::Wanted>,
}

impl Query {
    pub fn text(query: &str, year: Option<i32>, artist: Option<&str>) -> Self {
        Self {
            query: query.trim().to_lowercase(),
            year,
            imdb: false,
            artist: artist.map(|name| name.trim().to_lowercase()),
            store: None,
        }
    }
}

pub fn parse_tmdb(kind: &str, v: &Value) -> Option<Vec<Choice>> {
    let result_type = if kind == "anime" { "tv" } else { kind };
    let matches = if v["results"].is_array() {
        &v["results"]
    } else {
        &v[format!("{result_type}_results")]
    };
    if !matches.is_array() {
        return None;
    }
    Some(
        list(matches)
            .iter()
            .filter_map(|m| {
                Some(Choice {
                    kind: kind.into(),
                    ids: Claims::from([(
                        "tmdb".into(),
                        m["id"].as_i64().filter(|n| *n > 0)?.to_string(),
                    )]),
                    title: text(&m["title"]).or_else(|| text(&m["name"]))?,
                    date: text(&m["release_date"]).or_else(|| text(&m["first_air_date"])),
                    recording: None,
                    artist: None,
                    duration_ms: None,
                    store: None,
                    bind: false,
                })
            })
            .take(20)
            .collect(),
    )
}

/// Continue with a candidate that the client picked: the record it named.
pub async fn select(pool: &PgPool, jobs: &Client, actor: Uuid, token: Uuid) -> Result<Decision> {
    let mut conn = pool.acquire().await?;
    let Some(found) = lookup::record(&mut conn, token).await? else {
        return Ok(Decision::state("not_found"));
    };
    let evidence = lookup::Discovery {
        kind: found.api_kind,
        ids: found.ids,
        language: Some("en-US".into()),
        ..Default::default()
    };
    lookup::discover(pool, jobs, actor, &evidence).await
}

pub fn music(kind: &str, v: &Value) -> Option<Vec<Choice>> {
    let (path, _) = super::music::endpoint(kind)?;
    let index = match path {
        "release" => "releases",
        "release-group" => "release-groups",
        "work" => "works",
        "recording" => "recordings",
        "artist" => "artists",
        _ => return None,
    };
    let results = v[index].as_array()?;
    Some(
        results
            .iter()
            .filter_map(|m| {
                Some(Choice {
                    kind: kind.into(),
                    ids: Claims::from([(
                        "musicbrainz".into(),
                        super::music::mbid(&text(&m["id"])?)?,
                    )]),
                    title: text(&m["name"]).or_else(|| text(&m["title"]))?,
                    date: text(&m["date"]).or_else(|| text(&m["first-release-date"])),
                    recording: None,
                    artist: credit(m),
                    duration_ms: m["length"].as_i64().filter(|n| *n > 0),
                    store: None,
                    bind: false,
                })
            })
            .take(20)
            .collect(),
    )
}

/// The full artist credit of a MusicBrainz result.
pub(super) fn credit(row: &Value) -> Option<String> {
    let credit: String = list(&row["artist-credit"])
        .iter()
        .map(|c| {
            format!(
                "{}{}",
                c["name"].as_str().unwrap_or_default(),
                c["joinphrase"].as_str().unwrap_or_default()
            )
        })
        .collect();
    (!credit.is_empty()).then_some(credit)
}
