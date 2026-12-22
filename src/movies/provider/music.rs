use super::{Outcome, Prepared, Provider, SourceKey, login};
use crate::catalog::extras;
use reqwest::header::HeaderValue;

// AcoustID permits application-only lookup until 2027-01-01 UTC. Check
// per request so a worker kept running through the cutoff fails closed.
fn lookup_allowed(user: Option<&str>, now: std::time::SystemTime) -> bool {
    user.is_some_and(|s| !s.trim().is_empty())
        || now
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|t| t.as_secs() < 1_798_761_600)
}

// Application and user keys for one request, or None without a usable pair.
fn acoustid_keys(
    app: Option<&str>,
    user: Option<&str>,
    now: std::time::SystemTime,
) -> Option<(HeaderValue, Option<HeaderValue>)> {
    let header = |key: &str| {
        let mut value = HeaderValue::from_str(key).ok()?;
        value.set_sensitive(true);
        Some(value)
    };
    if !lookup_allowed(user, now) {
        return None;
    }
    let user = match user {
        Some(key) => Some(header(key)?),
        None => None,
    };
    Some((header(app?)?, user))
}

// Invalid application key (4), invalid user key (6), request not allowed (12),
// unknown application (17) and missing user key (21).
pub(super) fn acoustid_refused(data: &serde_json::Value) -> bool {
    matches!(data["error"]["code"].as_i64(), Some(4 | 6 | 12 | 17 | 21))
}

pub(super) fn merged_redirect(kind: &str, original: &str, location: &str) -> Option<String> {
    let (endpoint, _) = crate::catalog::music::endpoint(kind)?;
    let target = location
        .strip_prefix("https://musicbrainz.org/ws/2/")?
        .strip_prefix(endpoint)?
        .strip_prefix('/')?
        .split('?')
        .next()?;
    let canonical = crate::catalog::music::mbid(target)?;
    (canonical != original && canonical == target).then_some(canonical)
}

impl Provider {
    pub(super) async fn music(
        &self,
        pool: &sqlx::PgPool,
        key: &SourceKey,
        continuation: Option<&str>,
    ) -> Result<Prepared<'_>, Outcome> {
        let mut login_step = None;
        let mut song = None;
        let fixture_login = self.fixture_login();
        let request = match key.provider.as_str() {
            "acoustid" => {
                let mut req = self
                    .client
                    .post(format!("{}/v2/lookup", self.base("api.acoustid.org")));
                if !self.fixture {
                    let Some((app, user)) = acoustid_keys(
                        self.acoustid.as_deref(),
                        self.acoustid_user.as_deref(),
                        std::time::SystemTime::now(),
                    ) else {
                        return Err(Outcome::Disabled);
                    };
                    req = req.header("Acoustid-App-Key", app);
                    if let Some(user) = user {
                        req = req.header("Acoustid-User-Key", user);
                    }
                }
                let row:Result<Option<(i32,String)>,_>=sqlx::query_as("SELECT duration,fingerprint FROM fingerprint_input
                    JOIN source_record USING(generation) WHERE provider='acoustid' AND external=$1 AND expires>now()
                    AND (requested_by=$2 OR EXISTS(SELECT 1 FROM api_client WHERE id=requested_by))")
                    .bind(&key.external).bind(uuid::Uuid::nil()).fetch_optional(pool).await;
                let (duration, fp) = match row {
                    Ok(Some(r)) => r,
                    Ok(None) => return Err(Outcome::invalid("no fingerprint for this request")),
                    Err(_) => return Err(Outcome::Transient),
                };
                // Fingerprints have been restricted to the URL-safe alphabet during admission.
                req.header("Content-Type", "application/x-www-form-urlencoded")
                    .body(format!(
                        "meta=recordings+releasegroups&duration={duration}&fingerprint={fp}"
                    ))
            }
            "openopus" => self.client.get(format!(
                "{}/work/detail/{}.json",
                self.base("api.openopus.org"),
                key.external
            )),
            // Public link previews share the normal Spotify queue, cache and
            // backoff. Never change authentication mode in response to a 429.
            "spotify"
                if !self.fixture && self.spotify_id.is_none() && self.spotify_secret.is_none() =>
            {
                let kind = crate::catalog::optional::spotify_resource(key)
                    .ok_or(Outcome::invalid("stored Spotify key is malformed"))?;
                let url = format!("https://open.spotify.com/{kind}/{}", key.external);
                self.client
                    .get("https://open.spotify.com/oembed")
                    .query(&[("url", url)])
            }
            "tidal" | "spotify" => {
                let spotify = key.provider == "spotify";
                let (session, id, secret, endpoint) = if spotify {
                    (
                        &self.spotify_session,
                        &self.spotify_id,
                        &self.spotify_secret,
                        format!("{}/api/token", self.base("accounts.spotify.com")),
                    )
                } else {
                    (
                        &self.tidal_session,
                        &self.tidal_id,
                        &self.tidal_secret,
                        format!("{}/v1/oauth2/token", self.base("auth.tidal.com")),
                    )
                };
                let token = session.bearer();
                if self.fixture && !fixture_login || token.is_some() {
                    let resource = match key.kind.as_str() {
                        "artist" => "artists",
                        "recording" if spotify => "tracks",
                        "release" | "release_group" => "albums",
                        _ => return Err(Outcome::invalid("kind the provider does not serve")),
                    };
                    let mut request = if spotify {
                        self.client.get(format!(
                            "{}/v1/{resource}/{}",
                            self.base("api.spotify.com"),
                            key.external
                        ))
                    } else {
                        let mut r = self
                            .client
                            .get(format!(
                                "{}/v2/{resource}/{}",
                                self.base("openapi.tidal.com"),
                                key.external
                            ))
                            .query(&[("countryCode", "US")])
                            .header("Accept", "application/vnd.api+json");
                        if resource == "artists" {
                            r = r.query(&[("include", "profileArt,similarArtists")]);
                        }
                        r
                    };
                    if let Some(t) = token {
                        request = request.bearer_auth(t)
                    }
                    request
                } else {
                    let pair = id
                        .as_deref()
                        .zip(secret.as_deref())
                        .or(fixture_login.then_some(("fixture", "fixture")));
                    let Some((id, secret)) = pair else {
                        return Err(Outcome::Disabled);
                    };
                    login_step = Some(session);
                    login::client_credentials(&self.client, &endpoint, id, secret)
                }
            }
            "deezer" | "apple" if key.kind.starts_with("search_") => {
                let host = if key.provider == "deezer" {
                    "api.deezer.com"
                } else {
                    "itunes.apple.com"
                };
                crate::catalog::store_search::request(&self.client, &self.base(host), key)
                    .ok_or(Outcome::invalid("search key is malformed"))?
            }
            "apple" => {
                let mut req = self
                    .client
                    .get(format!("{}/lookup", self.base("itunes.apple.com")))
                    .query(&[("id", &key.external)]);
                if key.kind == "artist" {
                    req = req.query(&[("entity", "album"), ("limit", "100")]);
                } else if key.kind == "release" {
                    req = req.query(&[("entity", "song"), ("limit", "200")]);
                }
                req
            }
            "deezer" => {
                let path = match key.kind.as_str() {
                    "artist" => "artist",
                    "recording" => "track",
                    "release" | "release_group" | "album_preview" => "album",
                    _ => return Err(Outcome::invalid("kind the provider does not serve")),
                };
                self.client
                    .get(format!(
                        "{}/{path}/{}",
                        self.base("api.deezer.com"),
                        key.external
                    ))
                    .query(&[("limit", "100")])
            }
            "discogs" => {
                let path = match key.kind.as_str() {
                    "artist" => "artists",
                    "release_group" => "masters",
                    _ => "releases",
                };
                let mut req = self.client.get(format!(
                    "{}/{path}/{}",
                    self.base("api.discogs.com"),
                    key.external
                ));
                if let Some(t) = &self.discogs {
                    req = req.header(reqwest::header::AUTHORIZATION, format!("Discogs token={t}"));
                } else if !self.fixture {
                    return Err(Outcome::Disabled);
                }
                req
            }
            "listenbrainz" => {
                let id = key
                    .external
                    .strip_suffix("/similar")
                    .ok_or(Outcome::invalid("stored key lacks its suffix"))?;
                let (kind, param, algorithm) = if key.kind == "artist" {
                    (
                        "artists",
                        "artist_mbids",
                        "session_based_days_7500_session_300_contribution_5_threshold_10_limit_100_filter_True_skip_30",
                    )
                } else {
                    (
                        "recordings",
                        "recording_mbids",
                        "session_based_days_7500_session_300_contribution_5_threshold_15_limit_50_skip_30_top_n_listeners_1000",
                    )
                };
                self.client
                    .get(format!(
                        "{}/similar-{kind}/json",
                        self.base("labs.api.listenbrainz.org")
                    ))
                    .query(&[(param, id), ("algorithm", algorithm)])
            }
            "apple_music" => {
                let id = key
                    .external
                    .strip_suffix("/similar")
                    .ok_or(Outcome::invalid("stored key lacks its suffix"))?;
                let mut req = self
                    .client
                    .get(format!(
                        "{}/v1/catalog/us/artists/{id}/view/similar-artists",
                        self.base("api.music.apple.com")
                    ))
                    .query(&[("with", "attributes")]);
                if !self.fixture {
                    let token = std::env::var("HEYA_METADATA_APPLE_MUSIC_TOKEN")
                        .map_err(|_| Outcome::Disabled)?;
                    req = req.bearer_auth(token);
                }
                req
            }
            "trakt" => {
                let id = key
                    .external
                    .strip_suffix("/similar")
                    .ok_or(Outcome::invalid("stored key lacks its suffix"))?;
                let section = if key.kind == "movie" {
                    "movies"
                } else {
                    "shows"
                };
                let mut req = self
                    .client
                    .get(format!(
                        "{}/{section}/{id}/related",
                        self.base("api.trakt.tv")
                    ))
                    .header("trakt-api-version", "2");
                if !self.fixture {
                    let secret = std::env::var("HEYA_METADATA_TRAKT_CLIENT_ID")
                        .map_err(|_| Outcome::Disabled)?;
                    let mut header = reqwest::header::HeaderValue::from_str(&secret)
                        .map_err(|_| Outcome::Disabled)?;
                    header.set_sensitive(true);
                    req = req.header("trakt-api-key", header);
                }
                req
            }
            "lastfm" => {
                let (id, method) = if let Some(id) = key.external.strip_suffix("/similar") {
                    (
                        id,
                        if key.kind == "artist" {
                            "artist.getsimilar"
                        } else {
                            "track.getsimilar"
                        },
                    )
                } else {
                    (key.external.as_str(), "artist.getinfo")
                };
                let mut req = self
                    .client
                    .get(format!("{}/2.0/", self.base("ws.audioscrobbler.com")))
                    .query(&[("method", method), ("mbid", id), ("format", "json")]);
                if let Some(t) = &self.lastfm {
                    req = req.query(&[("api_key", t)])
                } else if !self.fixture {
                    return Err(Outcome::Disabled);
                }
                req
            }
            "lrclib" => {
                song = match extras::song(pool, key).await {
                    Ok(Some(s)) => Some(s),
                    // No usable album, artist or length yet. No HTTP response
                    // was received. Let a later enrichment retry after the TTL.
                    Ok(None) => return Err(Outcome::Missing),
                    Err(_) => return Err(Outcome::Transient),
                };
                self.client
                    .get(format!("{}/api/get", self.base("lrclib.net")))
                    // LRCLIB learns nothing about this installation.
                    .header(reqwest::header::USER_AGENT, "MetadataClient/1.0")
                    .query(&song)
            }
            "musicbrainz" if key.kind == "artist_url" => self
                .client
                .get(format!("{}/ws/2/url", self.base("musicbrainz.org")))
                .query(&[
                    ("resource", key.external.as_str()),
                    ("inc", "artist-rels"),
                    ("fmt", "json"),
                ]),
            "musicbrainz" if key.kind == "artist" && key.external.contains('/') => {
                let (id, offset) = crate::catalog::music::group_address(key)
                    .ok_or(Outcome::invalid("stored page key is malformed"))?;
                self.client
                    .get(format!(
                        "{}/ws/2/release-group",
                        self.base("musicbrainz.org")
                    ))
                    .query(&[
                        ("artist", id.as_str()),
                        ("inc", "artist-credits"),
                        ("limit", &crate::catalog::music::PAGE_SIZE.to_string()),
                        ("offset", &offset.to_string()),
                        ("fmt", "json"),
                    ])
            }
            "musicbrainz" => {
                let origin = if self.fixture {
                    &self.origin
                } else {
                    "https://musicbrainz.org"
                };
                let kind = key.kind.strip_prefix("search_").unwrap_or(&key.kind);
                let Some((path, includes)) = crate::catalog::music::endpoint(kind) else {
                    return Err(Outcome::invalid("kind the provider does not serve"));
                };
                if key.kind.starts_with("search_") {
                    let Ok(params) =
                        serde_json::from_str::<crate::catalog::candidates::Query>(&key.external)
                    else {
                        return Err(Outcome::invalid("search key is malformed"));
                    };
                    let (query, limit) =
                        crate::catalog::store_search::musicbrainz_query(key, &params);
                    self.client.get(format!("{origin}/ws/2/{path}")).query(&[
                        ("fmt", "json"),
                        ("limit", limit),
                        ("query", query.as_str()),
                    ])
                } else {
                    let id = match continuation {
                        Some(target) if crate::catalog::music::mergeable(kind) => {
                            crate::catalog::music::mbid(target)
                                .filter(|id| id != &key.external)
                                .ok_or(Outcome::invalid("merge target is malformed"))?
                        }
                        Some(_) => {
                            return Err(Outcome::invalid(
                                "merge target for a kind that cannot merge",
                            ));
                        }
                        None => key.external.clone(),
                    };
                    self.client
                        .get(format!("{origin}/ws/2/{path}/{id}"))
                        .query(&[("fmt", "json"), ("inc", includes)])
                }
            }
            "coverart" if let Some(location) = continuation => {
                if self.fixture || crate::catalog::music::archive_id(location).is_none() {
                    return Err(Outcome::invalid("stored cover location is malformed"));
                }
                self.client.get(location)
            }
            "coverart" => {
                let origin = if self.fixture {
                    &self.origin
                } else {
                    "https://coverartarchive.org"
                };
                let kind = if key.kind == "release_group" {
                    "release-group"
                } else {
                    "release"
                };
                self.client
                    .get(format!("{origin}/{kind}/{}/", key.external))
            }
            _ => return Err(Outcome::Disabled),
        };
        Ok(Prepared {
            request,
            login_step,
            song,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn acoustid_needs_usable_keys() {
        let start = UNIX_EPOCH + Duration::from_secs(1_798_761_600);
        let before = start - Duration::from_secs(1);
        assert!(acoustid_keys(None, None, before).is_none());
        assert!(acoustid_keys(None, Some("user"), start).is_none());
        assert!(acoustid_keys(Some("app"), None, before).is_some());
        assert!(acoustid_keys(Some("app"), None, start).is_none());
        assert!(acoustid_keys(Some("app\n"), Some("user"), start).is_none());
        let (app, user) = acoustid_keys(Some("app"), Some("user"), start).unwrap();
        assert!(app.is_sensitive() && user.unwrap().is_sensitive());
    }

    #[test]
    fn acoustid_refusals_are_not_other_errors() {
        let reply = |code| serde_json::json!({"status":"error","error":{"code":code}});
        for code in [4, 6, 12, 17, 21] {
            assert!(acoustid_refused(&reply(code)), "{code}");
        }
        // Bad fingerprint, internal error, outage and rate limit.
        for code in [3, 5, 13, 14] {
            assert!(!acoustid_refused(&reply(code)), "{code}");
        }
    }

    #[test]
    fn acoustid_user_key_cutover() {
        let start = UNIX_EPOCH + Duration::from_secs(1_798_761_600);
        assert!(lookup_allowed(None, start - Duration::from_secs(1)));
        assert!(!lookup_allowed(None, start));
        assert!(!lookup_allowed(Some(" "), start));
        assert!(lookup_allowed(
            Some("approved"),
            start + Duration::from_secs(1)
        ));
    }
}
