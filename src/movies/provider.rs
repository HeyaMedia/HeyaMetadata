//! One admitted provider call. The worker owns the budget and lease.
//! Request builders never send requests or follow redirects.
mod anime;
mod charts;
mod config;
mod listeners;
mod music;
mod normalize;
mod requests;
mod screen;

use super::{Movie, SourceKey, login};
use crate::{
    catalog::{model::Facts, more},
    response_body,
};
pub(crate) use config::only;
use normalize::parse;
use requests::Prepared;
use reqwest::{
    Client, StatusCode,
    header::{HeaderValue, RETRY_AFTER},
};
use std::time::SystemTime;
const MIB: usize = 1024 * 1024;
const QUOTA_BODY_LIMIT: usize = 16 * 1024;

#[derive(Clone)]
pub struct Provider {
    client: Client,
    lists: std::sync::Arc<crate::catalog::anime_sources::Lists>,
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
    /// The only providers that this process may ask. Empty: all that it knows.
    only: Vec<String>,
}

pub struct Payload {
    pub movie: Option<Movie>,
    pub facts: Facts,
}

pub enum Outcome {
    Continue(Option<String>),
    Previews,
    Video(super::video::Video),
    Results(Vec<crate::catalog::candidates::Choice>),
    Found(Box<Payload>),
    Disabled,
    Missing,
    Transient,
    Limited(u64),
    Parked(&'static str, u64),
    /// A ban, or a spent daily limit. Nothing is sent until it has passed.
    Banned(&'static str),
    /// An answer that cannot be used, and why. The reason is logged.
    Invalid(std::borrow::Cow<'static, str>),
    IdentityConflict,
    /// A 401 or 403 from a provider that takes no key. It can be about this one
    /// request, as when a title looks like an attack to its firewall.
    Denied(u16),
    Unauthorized,
}

/// Providers that are asked without a key, so none can be rejected.
fn keyless(provider: &str) -> bool {
    matches!(
        provider,
        "anilist"
            | "anime_lists"
            | "apple"
            | "coverart"
            | "deezer"
            | "kitsu"
            | "listenbrainz"
            | "musicbrainz"
            | "openopus"
            | "thexem"
            | "tvmaze"
            | "wikidata"
    )
}

impl Outcome {
    pub(super) fn invalid(reason: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self::Invalid(reason.into())
    }
}

pub(super) struct Reply {
    pub outcome: Outcome,
    pub hold: Option<u64>,
    pub raw: Option<Vec<u8>>,
}

/// Read an answer that was kept, without asking the provider again.
pub(crate) fn answered(body: &[u8], key: &SourceKey) -> Outcome {
    if key.provider == "anime_lists" {
        let facts = serde_json::from_slice(body)
            .ok()
            .and_then(|rows| crate::catalog::anime::mappings(&key.external, &rows).ok());
        return facts.map_or(Outcome::invalid("unreadable mapping rows"), |mut facts| {
            facts.ids.insert("tvdb".into(), key.external.clone());
            Outcome::Found(Box::new(Payload { movie: None, facts }))
        });
    }
    // A TVmaze lookup by another service's ID keeps the show that it led to.
    if key.provider == "tvmaze"
        && key.external.contains(':')
        && let Ok(data) = serde_json::from_slice::<serde_json::Value>(body)
        && let Some(id) = data["id"].as_u64()
    {
        return parse(
            body,
            &SourceKey::new("tvmaze", &key.kind, &id.to_string(), "und"),
        );
    }
    // The Cover Art Archive answers for one release of the release group.
    if key.provider == "coverart"
        && key.kind == "release_group"
        && let Ok(data) = serde_json::from_slice::<serde_json::Value>(body)
        && let Some((_, release)) = data["release"]
            .as_str()
            .and_then(|url| url.rsplit_once("/release/"))
    {
        let source = SourceKey::new("coverart", "release", release, "und");
        let mut outcome = parse(body, &source);
        if let Outcome::Found(payload) = &mut outcome {
            payload
                .facts
                .ids
                .insert("musicbrainz".into(), key.external.clone());
        }
        return outcome;
    }
    parse(body, key)
}

impl Provider {
    pub(crate) fn fixture(&self) -> bool {
        self.fixture
    }

    /// Send one request of a source in `catalog/more`. None: no whole answer.
    /// Errors are not logged, since an address can hold the key.
    pub(crate) async fn fetch(&self, request: &more::Request) -> Option<more::Answer> {
        let mut builder = self
            .client
            .get(format!("{}{}", self.base(request.host), request.path))
            .query(&request.query);
        let secret = |value: &str| {
            let mut value = HeaderValue::from_str(value).ok()?;
            value.set_sensitive(true);
            Some(value)
        };
        if let Some(token) = &request.bearer {
            builder = builder.header("Authorization", secret(&format!("Bearer {token}"))?);
        }
        if let Some((name, value)) = &request.header {
            builder = builder.header(*name, secret(value)?);
        }
        let response = builder.send().await.ok()?;
        let after = response.headers().get(RETRY_AFTER);
        Some(more::Answer {
            wait: after.is_some().then(|| retry_after(after)),
            status: response.status().as_u16(),
            body: response_body::read(response, 8 * MIB).await.ok()?,
        })
    }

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

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        pool: &sqlx::PgPool,
        key: &SourceKey,
        continuation: Option<&str>,
        attempt: i32,
        hold: &mut Option<u64>,
        raw: &mut Option<Vec<u8>>,
    ) -> Outcome {
        if key.provider == "anime_lists" {
            return match self
                .lists
                .lookup(&key.external, self.fixture.then_some(&self.origin))
                .await
            {
                Ok(Some((facts, bytes))) => {
                    *raw = Some(bytes);
                    Outcome::Found(Box::new(Payload { movie: None, facts }))
                }
                Ok(None) => Outcome::Missing,
                Err(error) => {
                    tracing::warn!(key = %key.external, error = %crate::redact::error(&error),
                        "could not read the anime lists");
                    Outcome::Parked("mapping_unavailable", 300)
                }
            };
        }
        let mut youtube_song = None;
        let Prepared {
            request: req,
            login_step,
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
                        ("maxResults", "25"),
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
            }
        } else {
            match self.prepare(key, continuation).await {
                Ok(request) => request,
                Err(outcome) => return outcome,
            }
        };
        let Ok(response) = req.send().await else {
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
                if key.provider == "musicbrainz"
                    && crate::catalog::music::mergeable(&key.kind)
                    && continuation.is_none() =>
            {
                // Queue another rate-limited request. Never pass a redirect URL
                // or its query string to the HTTP client.
                return headers
                    .get(reqwest::header::LOCATION)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|url| music::merged_redirect(&key.kind, &key.external, url))
                    .map_or(Outcome::invalid("unusable MusicBrainz redirect"), |id| {
                        Outcome::Continue(Some(id))
                    });
            }
            StatusCode::MOVED_PERMANENTLY
                if key.provider == "tvmaze"
                    && continuation.is_none()
                    && crate::catalog::tvmaze::lookup(&key.external).is_some() =>
            {
                return headers
                    .get(reqwest::header::LOCATION)
                    .and_then(|h| h.to_str().ok())
                    .and_then(crate::catalog::tvmaze::redirect)
                    .map_or(Outcome::invalid("unusable TVmaze redirect"), |id| {
                        Outcome::Continue(Some(id.into()))
                    });
            }
            StatusCode::TEMPORARY_REDIRECT | StatusCode::FOUND
                if key.provider == "coverart" && !self.fixture =>
            {
                let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Outcome::invalid("redirect without a location");
                };
                if crate::catalog::music::transfer(key, continuation, location) {
                    return Outcome::Continue(Some(location.into()));
                }
                return Outcome::invalid("redirect to an unexpected address");
            }
            StatusCode::NOT_FOUND => return Outcome::Missing,
            // OMDb refuses a spent daily limit with the status of a bad key.
            StatusCode::UNAUTHORIZED if key.provider == "omdb" => {
                let body = response_body::prefix(response, QUOTA_BODY_LIMIT).await;
                return match parse(&body, key) {
                    Outcome::Banned(code) => Outcome::Banned(code),
                    _ => Outcome::Unauthorized,
                };
            }
            StatusCode::FORBIDDEN if key.provider == "youtube" => {
                let body = response_body::prefix(response, QUOTA_BODY_LIMIT).await;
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
            // The anonymous iTunes search refuses excess traffic with 403.
            // There is no credential to reject, so do not pause the provider.
            StatusCode::FORBIDDEN if key.provider == "apple" && key.kind.starts_with("search_") => {
                return Outcome::Limited(retry_after(after));
            }
            status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
                if keyless(&key.provider)
                    // Public previews are all that is asked without a client.
                    || key.provider == "spotify" && self.spotify_id.is_none() && !self.fixture =>
            {
                return Outcome::Denied(status.as_u16());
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
                    let body = response_body::prefix(response, QUOTA_BODY_LIMIT).await;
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
                    || matches!(key.provider.as_str(), "musicbrainz" | "coverart") =>
            {
                return Outcome::Limited(overload_delay(after, attempt));
            }
            s if s.is_server_error() || s == StatusCode::REQUEST_TIMEOUT => {
                return Outcome::Transient;
            }
            status => {
                return Outcome::invalid(format!("unexpected HTTP status {status}"));
            }
        }
        // TMDb includes the full guest cast for series and episode lists
        // for seasons. Keep larger reads bounded per concurrent fetch.
        let limit = match (key.provider.as_str(), key.kind.as_str()) {
            ("tmdb", "tv" | "anime" | "season" | "anime_season") => 16 * MIB,
            // A popular song has many recordings, each with many release groups.
            ("musicbrainz", "search_recording") => 8 * MIB,
            _ => 2 * MIB,
        };
        let body = match response_body::read(response, limit).await {
            Ok(body) => body,
            Err(response_body::Error::TooLarge) => {
                return Outcome::invalid("answer is over the size limit");
            }
            Err(response_body::Error::Read(_)) => return Outcome::Transient,
        };
        if let Some(target) = youtube_song {
            return target.parse(&body, continuation);
        }
        if let Some(session) = login_step {
            return session.save(&key.provider, &body);
        }
        *raw = Some(body.clone());
        if key.provider == "musicbrainz" && crate::catalog::music::mergeable(&key.kind) {
            // MusicBrainz can also answer a merged ID with the current record.
            let target = continuation.map(str::to_owned).or_else(|| {
                crate::catalog::music::mbid(&key.external)?;
                let data: serde_json::Value = serde_json::from_slice(&body).ok()?;
                crate::catalog::music::mbid(data["id"].as_str()?)
            });
            // Parsing against the verified target still rejects an unrelated
            // response. The original source key remains the receipt identity.
            if let Some(id) = target.filter(|id| *id != key.external) {
                let target = SourceKey::new("musicbrainz", &key.kind, &id, &key.language);
                return parse(&body, &target);
            }
        }
        if key.provider == "tvmaze"
            && let Some(id) = continuation
        {
            let Some((scheme, value)) = key.external.split_once(':') else {
                return Outcome::invalid("stored TVmaze key is malformed");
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
                return Outcome::invalid("stored cover location is malformed");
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_collections_are_misses_but_wrong_shapes_are_invalid() {
        for (provider, external, body) in [
            ("listenbrainz", "id/similar", "[]"),
            (
                "lastfm",
                "id/similar",
                r#"{"similarartists":{"artist":[]}}"#,
            ),
            ("deezer", "123/top", r#"{"data":[],"total":0}"#),
        ] {
            let key = SourceKey::new(provider, "artist", external, "und");
            assert!(matches!(parse(body.as_bytes(), &key), Outcome::Missing));
            assert!(matches!(parse(b"{}", &key), Outcome::Invalid(_)));
        }
    }

    #[test]
    fn apple_empty_recording_lookup_is_a_miss_only_for_a_consistent_response() {
        let key = SourceKey::new("apple", "recording", "123", "und");
        let result = |body: &str| parse(body.as_bytes(), &key);
        assert!(matches!(
            result(r#"{"resultCount":0,"results":[]}"#),
            Outcome::Missing
        ));
        for body in [
            r#"{"resultCount":1,"results":[]}"#,
            r#"{"resultCount":0}"#,
            r#"{"resultCount":0,"results":[],"errorMessage":"invalid"}"#,
        ] {
            assert!(matches!(result(body), Outcome::Invalid(_)));
        }
    }

    #[test]
    fn a_recording_redirect_requires_a_new_mbid_at_the_same_endpoint() {
        let old = "0cc4c900-309b-464a-aa44-f795ff8e144b";
        let current = "8aefc52f-cad1-49d5-9136-d674ff4d59dc";
        let base = "https://musicbrainz.org/ws/2/recording";
        let url = format!("{base}/{current}?fmt=json&inc=artist-credits");
        assert_eq!(
            music::merged_redirect("recording", old, &url).as_deref(),
            Some(current)
        );
        for other in [
            format!("{base}/{old}"),
            format!("{base}/bad-id"),
            format!("{base}/{current}/extra"),
            url.replace("recording", "release"),
            url.replace("musicbrainz.org", "musicbrainz.org.example"),
        ] {
            assert!(music::merged_redirect("recording", old, &other).is_none());
        }
        let key = SourceKey::new("musicbrainz", "recording", current, "und");
        let body = |id| format!(r#"{{"id":"{id}","title":"Track"}}"#);
        assert!(matches!(
            parse(body(old).as_bytes(), &key),
            Outcome::Invalid(_)
        ));
        assert!(matches!(
            parse(body(current).as_bytes(), &key),
            Outcome::Found(_)
        ));
    }

    #[test]
    fn omdb_requires_both_media_type_and_imdb_id() {
        for (kind, expected) in [
            ("movie", "movie"),
            ("tv", "series"),
            ("anime", "series"),
            ("episode", "episode"),
            ("anime_episode", "episode"),
        ] {
            let key = SourceKey::new("omdb", kind, "tt1234567", "und");
            let mut data = serde_json::json!({"Response":"True","Type":expected,"imdbID":"tt1234567","Ratings":[{"Source":"Internet Movie Database","Value":"8/10"}]});
            let result = |v: &serde_json::Value| parse(&serde_json::to_vec(v).unwrap(), &key);
            assert!(matches!(result(&data), Outcome::Found(_)));
            // OMDb has the ID as another kind, so nothing for this one.
            data["Type"] = "game".into();
            assert!(matches!(result(&data), Outcome::Missing));
            data["Type"] = expected.into();
            data["imdbID"] = "tt1111111".into();
            assert!(matches!(result(&data), Outcome::Invalid(_)));
        }
    }

    #[test]
    fn unrated_requires_a_confirmed_movie_and_an_empty_array() {
        let key = SourceKey::new("omdb", "movie", "tt1234567", "und");
        let mut data = serde_json::json!({"Response":"True", "Type":"movie", "imdbID":"tt1234567","Ratings":[]});
        let response = |v: &serde_json::Value| parse(&serde_json::to_vec(v).unwrap(), &key);
        assert!(matches!(response(&data), Outcome::Missing));
        data["imdbID"] = "tt1111111".into();
        assert!(matches!(response(&data), Outcome::Invalid(_)));
        data["imdbID"] = "tt1234567".into();
        data["Ratings"] = serde_json::Value::Null;
        assert!(matches!(response(&data), Outcome::Invalid(_)));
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
                Outcome::Invalid(_)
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
