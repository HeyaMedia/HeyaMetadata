//! One admitted provider call. The worker owns the budget and lease.
//! Request builders never send requests or follow redirects.
mod anime;
mod config;
mod music;
mod normalize;
mod requests;
mod screen;

use super::{Movie, SourceKey, login};
use crate::catalog::model::Facts;
use normalize::parse;
use requests::Prepared;
use reqwest::{
    Client, StatusCode,
    header::{HeaderValue, RETRY_AFTER},
};
use std::time::SystemTime;
const MIB: usize = 1024 * 1024;

#[derive(Clone)]
pub struct Provider {
    client: Client,
    origin: String,
    token: Option<String>,
    omdb: Option<String>,
    fixture: bool,
    fanart: Option<String>,
    tvdb: Option<String>,
    tvdb_key: Option<String>,
    spotify_id: Option<String>,
    spotify_secret: Option<String>,
    spotify_session: login::Session,
    tidal_id: Option<String>,
    tidal_secret: Option<String>,
    tvdb_session: login::Session,
    tidal_session: login::Session,
    anidb_client: Option<String>,
    mal_client: Option<String>,
    discogs: Option<String>,
    lastfm: Option<String>,
    youtube: Option<String>,
    enabled: Vec<String>,
    acoustid: Option<String>,
    acoustid_user: Option<String>,
}

pub struct Payload {
    pub movie: Option<Movie>,
    pub facts: Facts,
}

pub enum Outcome {
    Continue(Option<String>),
    Previews(std::collections::BTreeMap<String, String>),
    Video(super::video::Video),
    Results(Vec<crate::catalog::candidates::Choice>),
    Found(Box<Payload>),
    Disabled,
    Missing,
    Transient,
    Limited(u64),
    Parked(&'static str, u64),
    Invalid,
    IdentityConflict,
    Unauthorized,
}

pub(super) struct Reply {
    pub outcome: Outcome,
    pub hold: Option<u64>,
    pub raw: Option<Vec<u8>>,
}

impl Provider {
    pub(super) async fn load(
        &self,
        pool: &sqlx::PgPool,
        key: &SourceKey,
        continuation: Option<&str>,
        attempt: i32,
    ) -> Reply {
        let mut hold = None;
        let mut raw = None;
        let outcome = self
            .request(pool, key, continuation, attempt, &mut hold, &mut raw)
            .await;
        Reply { outcome, hold, raw }
    }

    async fn request(
        &self,
        pool: &sqlx::PgPool,
        key: &SourceKey,
        continuation: Option<&str>,
        attempt: i32,
        hold: &mut Option<u64>,
        raw: &mut Option<Vec<u8>>,
    ) -> Outcome {
        let mut youtube_song = None;
        let Prepared {
            request: req,
            login_step,
            song,
        } = if key.provider == "youtube" {
            let Ok(Some(target)) = super::video::lookup(pool, key).await else {
                return Outcome::Missing;
            };
            let Some(query) = target.query() else {
                return Outcome::Missing;
            };
            let origin = self.base("www.googleapis.com");
            let mut request = if let Some(ids) = continuation {
                self.client.get(format!("{origin}/youtube/v3/videos")).query(&[
                    ("part","snippet,status,contentDetails"), ("id",ids),
                    ("fields","items(id,snippet(title,channelId,channelTitle,liveBroadcastContent),status(privacyStatus,embeddable),contentDetails(duration,contentRating))")
                ])
            } else {
                self.client
                    .get(format!("{origin}/youtube/v3/search"))
                    .query(&[
                        ("part", "snippet"),
                        ("type", "video"),
                        ("videoEmbeddable", "true"),
                        ("videoSyndicated", "true"),
                        ("maxResults", "8"),
                        ("fields", "items(id/videoId)"),
                        ("q", &query),
                    ])
            };
            if !self.fixture {
                let Some(mut value) = self
                    .youtube
                    .as_deref()
                    .and_then(|v| HeaderValue::from_str(v).ok())
                else {
                    return Outcome::Disabled;
                };
                value.set_sensitive(true);
                request = request.header("X-Goog-Api-Key", value);
            }
            youtube_song = Some(target);
            Prepared {
                request,
                login_step: None,
                song: None,
            }
        } else {
            match self.prepare(pool, key, continuation).await {
                Ok(request) => request,
                Err(outcome) => return outcome,
            }
        };
        let Ok(mut response) = req.send().await else {
            return Outcome::Transient;
        };
        if login_step.is_some()
            && response.status().is_client_error()
            && response.status() != StatusCode::TOO_MANY_REQUESTS
        {
            return Outcome::Unauthorized;
        }
        let headers = response.headers();
        let after = headers.get(RETRY_AFTER);
        // A successful last request can exhaust a shared window. Publish
        // its data and pause subsequent starts in the same transaction.
        if response.status().is_success() {
            let exhausted = match key.provider.as_str() {
                "discogs" => headers.get("x-discogs-ratelimit-remaining"),
                "anilist" => headers.get("x-ratelimit-remaining"),
                _ => None,
            }
            .is_some_and(|h| h.as_bytes() == b"0");
            if exhausted {
                *hold = Some(retry_after(after))
            }
        }
        match response.status() {
            StatusCode::OK => {}
            StatusCode::MOVED_PERMANENTLY
                if key.provider == "tvmaze"
                    && continuation.is_none()
                    && crate::catalog::tvmaze::lookup(&key.external).is_some() =>
            {
                return headers
                    .get(reqwest::header::LOCATION)
                    .and_then(|h| h.to_str().ok())
                    .and_then(crate::catalog::tvmaze::redirect)
                    .map_or(Outcome::Invalid, |id| Outcome::Continue(Some(id.into())));
            }
            StatusCode::TEMPORARY_REDIRECT | StatusCode::FOUND
                if key.provider == "coverart" && !self.fixture =>
            {
                let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Outcome::Invalid;
                };
                if crate::catalog::music::transfer(key, continuation, location) {
                    return Outcome::Continue(Some(location.into()));
                }
                return Outcome::Invalid;
            }
            StatusCode::NOT_FOUND => return Outcome::Missing,
            StatusCode::FORBIDDEN if key.provider == "youtube" => {
                let mut body = Vec::new();
                while let Ok(Some(chunk)) = response.chunk().await {
                    if body.len() + chunk.len() > 16384 {
                        break;
                    }
                    body.extend_from_slice(&chunk);
                }
                if let Ok(data) = serde_json::from_slice::<serde_json::Value>(&body)
                    && matches!(
                        data["error"]["errors"][0]["reason"].as_str(),
                        Some("quotaExceeded" | "dailyLimitExceeded" | "rateLimitExceeded")
                    )
                {
                    return Outcome::Parked("provider_quota", 3600);
                }
                return Outcome::Unauthorized;
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                match key.provider.as_str() {
                    "tvdb" => self.tvdb_session.clear(),
                    "tidal" => self.tidal_session.clear(),
                    "spotify" => self.spotify_session.clear(),
                    _ => {}
                }
                return Outcome::Unauthorized;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let delay = retry_after(after);
                if key.provider == "spotify" {
                    let mut body = Vec::new();
                    while let Ok(Some(chunk)) = response.chunk().await {
                        if body.len() + chunk.len() > 16384 {
                            break;
                        }
                        body.extend_from_slice(&chunk);
                    }
                    if let Ok(data) = serde_json::from_slice::<serde_json::Value>(&body)
                        && data["error"]["reason"] == "QUOTA_EXCEEDED"
                    {
                        return Outcome::Parked("provider_quota", delay);
                    }
                }
                return Outcome::Limited(delay);
            }
            StatusCode::SERVICE_UNAVAILABLE
                if after.is_some()
                    || matches!(key.provider.as_str(), "musicbrainz" | "coverart" | "lrclib") =>
            {
                return Outcome::Limited(overload_delay(after, attempt));
            }
            s if s.is_server_error() || s == StatusCode::REQUEST_TIMEOUT => {
                return Outcome::Transient;
            }
            _ => return Outcome::Invalid,
        }
        // TMDB embeds the full episode list, including guest credits, in a season.
        let limit = match (key.provider.as_str(), key.kind.as_str()) {
            ("tmdb", "season" | "anime_season") => 4 * MIB,
            _ => 2 * MIB,
        };
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if body.len() + chunk.len() <= limit => {
                    body.extend_from_slice(&chunk)
                }
                Ok(Some(_)) => return Outcome::Invalid,
                Ok(None) => break,
                Err(_) => return Outcome::Transient,
            }
        }
        if let Some(target) = youtube_song {
            return target.parse(&body, continuation);
        }
        if let Some(session) = login_step {
            return session.save(&key.provider, &body);
        }
        if (crate::archive::capture_enabled()
            || crate::archive::evidence::enabled(pool)
                .await
                .unwrap_or(false))
            && !matches!(key.provider.as_str(), "youtube" | "acoustid" | "lrclib")
            && !matches!(key.kind.as_str(), "album_preview" | "track_video")
        {
            *raw = Some(body.clone());
        }
        if key.provider == "tvmaze"
            && let Some(id) = continuation
        {
            let Some((scheme, value)) = key.external.split_once(':') else {
                return Outcome::Invalid;
            };
            let detail = SourceKey::new("tvmaze", &key.kind, id, "und");
            let result = parse(&body, &detail);
            if let Outcome::Found(payload) = &result
                && payload.facts.ids.get(scheme).map(String::as_str) != Some(value)
            {
                return Outcome::IdentityConflict;
            }
            return result;
        }
        if key.provider == "coverart"
            && let Some(location) = continuation
        {
            let Some(release) = crate::catalog::music::archive_id(location) else {
                return Outcome::Invalid;
            };
            let source = SourceKey::new("coverart", "release", &release, "und");
            let mut outcome = parse(&body, &source);
            if let Outcome::Found(payload) = &mut outcome {
                payload
                    .facts
                    .ids
                    .insert("musicbrainz".into(), key.external.clone());
            }
            return outcome;
        }
        if let Some(song) = song {
            return serde_json::from_slice(&body)
                .ok()
                .and_then(|v| song.parse(key, &v))
                .map_or(Outcome::Invalid, |facts| {
                    Outcome::Found(Box::new(Payload { movie: None, facts }))
                });
        }
        parse(&body, key)
    }
}

// A busy upstream may suggest the same short wait on every 503. Spread
// consecutive attempts apart and leave the gate closed after the final one.
fn overload_delay(after: Option<&HeaderValue>, attempt: i32) -> u64 {
    retry_after(after).max(match attempt {
        1 => 15,
        2 => 120,
        _ => 300,
    })
}

fn retry_after(value: Option<&HeaderValue>) -> u64 {
    let Some(s) = value.and_then(|v| v.to_str().ok()) else {
        return 60;
    };
    s.parse()
        .ok()
        .or_else(|| {
            let delta = httpdate::parse_http_date(s)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()?;
            Some(delta.as_secs() + 1)
        })
        .unwrap_or(60)
        .clamp(1, i32::MAX as u64)
}

impl Provider {
    /// At most two enrichments for an identified seed. Never fetch a
    /// recommended item or issue a second round for an enrichment itself.
    pub(super) async fn enrich_suggestions(
        &self,
        pool: &sqlx::PgPool,
        jobs: &riverqueue::Client,
        key: &SourceKey,
        generation: uuid::Uuid,
    ) -> anyhow::Result<()> {
        use crate::catalog::{extras, model::Claims, suggestions};
        let automatic =
            !self.fixture || self.enabled.iter().any(|s| s == "fixture_recommendations");
        let related = key.kind == "artist"
            && (key.external.ends_with("/similar")
                || key.external.ends_with("/related")
                || key.provider == "tidal");
        let mut sections = Vec::new();
        if automatic && !key.external.contains('/') {
            match (key.provider.as_str(), key.kind.as_str()) {
                ("musicbrainz", "artist" | "recording") => {
                    sections.push("listenbrainz");
                    if key.kind == "recording" && self.lastfm.is_some() {
                        sections.push("lastfm_similar");
                    }
                }
                ("lastfm", "artist") => sections.push("lastfm_similar"),
                ("deezer", "artist") => sections.push("similar"),
                ("apple", "artist")
                    if std::env::var_os("HEYA_METADATA_APPLE_MUSIC_TOKEN").is_some() =>
                {
                    sections.push("apple_similar")
                }
                ("tmdb", "movie" | "tv" | "anime")
                    if std::env::var_os("HEYA_METADATA_TRAKT_CLIENT_ID").is_some() =>
                {
                    sections.push("trakt")
                }
                _ => {}
            }
        }
        let reconcile = related && crate::musicbrainz::read_enabled();
        if sections.is_empty() && !reconcile {
            return Ok(());
        }
        let owner:Option<uuid::Uuid>=sqlx::query_scalar("SELECT entity_id FROM source_record WHERE generation=$1 AND state='ready' AND entity_id IS NOT NULL")
            .bind(generation).fetch_optional(pool).await?;
        let Some(owner) = owner else { return Ok(()) };
        if reconcile {
            crate::musicbrainz::link_artists(pool, Some(owner), None, 100).await?;
        }
        if !sections.is_empty() {
            let ids: Claims = sqlx::query_as::<_, (String, String)>(
                "SELECT scheme,value FROM claim WHERE entity_id=$1",
            )
            .bind(owner)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
            for section in sections {
                if let Some(extra) = suggestions::key(section, &key.kind, &ids)
                    .or_else(|| extras::key(section, &key.kind, &ids))
                {
                    super::admit(
                        pool,
                        jobs,
                        uuid::Uuid::nil(),
                        &extra,
                        Some(owner),
                        false,
                        None,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrated_requires_a_confirmed_movie_and_an_empty_array() {
        let key = SourceKey::new("omdb", "movie", "tt1234567", "und");
        let mut data = serde_json::json!({"Response":"True", "Type":"movie", "imdbID":"tt1234567","Ratings":[]});
        let response = |v: &serde_json::Value| parse(&serde_json::to_vec(v).unwrap(), &key);
        assert!(matches!(response(&data), Outcome::Missing));
        data["imdbID"] = "tt1111111".into();
        assert!(matches!(response(&data), Outcome::Invalid));
        data["imdbID"] = "tt1234567".into();
        data["Ratings"] = serde_json::Value::Null;
        assert!(matches!(response(&data), Outcome::Invalid));
    }
    #[test]
    fn overload_escalates_and_never_shortens_retry_after() {
        let short = HeaderValue::from_static("1");
        assert_eq!(
            [1, 2, 3].map(|n| overload_delay(Some(&short), n)),
            [15, 120, 300]
        );
        assert_eq!(overload_delay(None, 1), 60);
        assert_eq!(
            overload_delay(Some(&HeaderValue::from_static("100000")), 3),
            100000
        );
    }
    #[test]
    fn rejects_wrong_identity_and_empty_titles() {
        for body in [
            r#"{"id":2,"title":"Wrong"}"#,
            r#"{"id":1,"title":" "}"#,
            "{}",
            "broken",
        ] {
            assert!(matches!(
                parse(
                    body.as_bytes(),
                    &SourceKey::new("tmdb", "movie", "1", "en-US")
                ),
                Outcome::Invalid
            ));
        }
    }

    #[test]
    fn normalizes_without_inventing_a_date() {
        let body = br#"{
            "id": 1, "title": "Test", "release_date": "",
            "genres": [{"id": 2, "name": "B"}, {"id": 1, "name": "A"}]
        }"#;
        let Outcome::Found(payload) = parse(body, &SourceKey::new("tmdb", "movie", "1", "en-US"))
        else {
            panic!("expected a valid movie");
        };
        let movie = payload.movie.unwrap();
        assert_eq!(movie.release_date, None);
        assert_eq!(movie.genres[0].id, 1);
    }

    #[test]
    fn rate_limit_has_a_nonzero_delay() {
        assert_eq!(retry_after(None), 60);
        assert_eq!(retry_after(Some(&HeaderValue::from_static("30"))), 30);
        assert_eq!(retry_after(Some(&HeaderValue::from_static("0"))), 1);
    }
}
