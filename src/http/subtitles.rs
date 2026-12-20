//! Opt-in, installation-private OpenSubtitles access. No background work or retries.
use std::{
    collections::VecDeque,
    env,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime},
};

use aide::axum::{ApiRouter, routing::post_with};
use axum::{
    Json,
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use heya_metadata_api::subtitles::{
    SubtitleCandidate, SubtitleIdentity, SubtitleReply as Reply, SubtitleRequest as Request,
};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::shared::{Actor, authenticated};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/subtitles",
            post_with(subtitles, |op| {
                authenticated("Subtitles", op)
                    .id("subtitles")
                    .summary(
                        "Check availability, search or acquire one short-lived subtitle choice",
                    )
                    .response::<200, Json<Reply>>()
            }),
        )
        .layer(DefaultBodyLimit::max(2048))
}

struct Config {
    installation: Uuid,
    key: String,
    username: String,
    password: String,
    http: Client,
}

fn configuration() -> Option<Config> {
    let read = |key| env::var(key).ok().filter(|v| !v.trim().is_empty());
    Some(Config {
        installation: read("HEYA_OPENSUBTITLES_INSTALLATION")?.parse().ok()?,
        key: read("HEYA_OPENSUBTITLES_API_KEY")?,
        username: read("HEYA_OPENSUBTITLES_USERNAME")?,
        password: read("HEYA_OPENSUBTITLES_PASSWORD")?,
        http: Client::builder()
            .user_agent(concat!("Heya v", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .https_only(true)
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(6))
            .build()
            .ok()?,
    })
}

struct Login {
    host: String,
    token: String,
    until: Instant,
}

#[derive(Default)]
struct Provider {
    login: Option<Login>,
    rejected: bool,
    next: Option<Instant>,
    quota: Option<Instant>,
    choices: VecDeque<(Uuid, u64, Instant)>,
}

static CONFIG: LazyLock<Option<Config>> = LazyLock::new(configuration);
static PROVIDER: LazyLock<Mutex<Provider>> = LazyLock::new(|| Mutex::new(Provider::default()));

async fn subtitles(Actor(id): Actor, Json(request): Json<Request>) -> Response {
    let result = match CONFIG.as_ref() {
        Some(config) if config.installation == id => match PROVIDER.try_lock() {
            Ok(mut provider) => {
                tokio::time::timeout(Duration::from_secs(9), provider.run(config, request))
                    .await
                    .unwrap_or(Err(Reply::Unavailable))
                    .unwrap_or_else(|e| e)
            }
            Err(_) => Reply::Limited { retry_seconds: 2 },
        },
        _ => Reply::Disabled,
    };
    ([("cache-control", "private, no-store")], Json(result)).into_response()
}

fn delay(until: Option<Instant>) -> Option<u64> {
    until?
        .checked_duration_since(Instant::now())
        .map(|d| d.as_secs() + 1)
}

fn reset_in(body: &Value) -> u64 {
    if let Some(value) = body["reset_time"].as_str() {
        let times: Vec<u64> = value
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|s| s.parse().ok())
            .take(2)
            .collect();
        if let [hours, minutes] = times[..] {
            return (hours.min(24) * 3600 + minutes.min(59) * 60 + 60).min(86_400);
        }
    }
    3600
}

async fn bytes(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Reply> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Reply::Unavailable)? {
        if chunk.len() > limit - body.len() {
            return Err(Reply::InvalidSubtitle);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl Provider {
    async fn call(&mut self, builder: RequestBuilder, login: bool) -> Result<Value, Reply> {
        self.next = Some(Instant::now() + Duration::from_secs(1));
        let response = builder.send().await.map_err(|_| Reply::Unavailable)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_seconds = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.parse::<u64>().ok().or_else(|| {
                        httpdate::parse_http_date(s)
                            .ok()?
                            .duration_since(SystemTime::now())
                            .ok()
                            .map(|d| d.as_secs() + 1)
                    })
                })
                .unwrap_or(60)
                .clamp(1, 86_400);
            self.next = Some(Instant::now() + Duration::from_secs(retry_seconds));
            return Err(Reply::Limited { retry_seconds });
        }
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            self.login = None;
            self.rejected = login || status == StatusCode::FORBIDDEN;
            return Err(if self.rejected {
                Reply::CredentialsRejected
            } else {
                Reply::Unavailable
            });
        }
        let data = bytes(response, 1_048_576).await?;
        if status == StatusCode::NOT_ACCEPTABLE {
            let retry_seconds = reset_in(&serde_json::from_slice(&data).unwrap_or_default());
            self.quota = Some(Instant::now() + Duration::from_secs(retry_seconds));
            return Err(Reply::Quota { retry_seconds });
        }
        if !status.is_success() {
            return Err(Reply::Unavailable);
        }
        serde_json::from_slice(&data).map_err(|_| Reply::Unavailable)
    }

    async fn run(&mut self, config: &Config, input: Request) -> Result<Reply, Reply> {
        if self.rejected {
            return Err(Reply::CredentialsRejected);
        }
        if let Some(retry_seconds) = delay(self.quota) {
            return Err(Reply::Quota { retry_seconds });
        }
        if matches!(input, Request::Status) {
            return Ok(Reply::Ready);
        }
        if let Some(retry_seconds) = delay(self.next) {
            return Err(Reply::Limited { retry_seconds });
        }
        self.choices.retain(|(_, _, until)| *until > Instant::now());
        let json_post = |url: &str, body: Value| {
            config
                .http
                .post(url)
                .header("Content-Type", "application/json")
                .body(body.to_string())
        };
        if self
            .login
            .as_ref()
            .is_none_or(|session| session.until <= Instant::now())
        {
            let request = json_post(
                "https://api.opensubtitles.com/api/v1/login",
                json!({"username": config.username, "password": config.password}),
            );
            let info = self
                .call(request.header("Api-Key", &config.key), true)
                .await?;
            let host = info["base_url"].as_str().ok_or(Reply::Unavailable)?;
            if !matches!(host, "api.opensubtitles.com" | "vip-api.opensubtitles.com") {
                return Err(Reply::Unavailable);
            }
            self.login = Some(Login {
                host: host.into(),
                token: info["token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(Reply::Unavailable)?
                    .into(),
                until: Instant::now() + Duration::from_secs(8 * 3600),
            });
        }
        let login = self.login.as_ref().ok_or(Reply::Unavailable)?;
        let base = format!("https://{}/api/v1", login.host);
        let auth = |r: RequestBuilder| r.header("Api-Key", &config.key).bearer_auth(&login.token);
        match input {
            Request::Status => Ok(Reply::Ready),
            Request::Search {
                identity,
                language,
                moviehash,
                hearing_impaired,
                forced,
            } => {
                if language.len() != 2
                    || !language.bytes().all(|b| b.is_ascii_lowercase())
                    || moviehash
                        .as_ref()
                        .is_some_and(|s| s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(Reply::Unavailable);
                }
                let flag = |value| if value { "only" } else { "exclude" };
                let mut request = config.http.get(format!("{base}/subtitles")).query(&[
                    ("languages", language.as_str()),
                    ("hearing_impaired", flag(hearing_impaired)),
                    ("foreign_parts_only", flag(forced)),
                    ("ai_translated", "exclude"),
                    ("machine_translated", "exclude"),
                ]);
                request = match identity {
                    SubtitleIdentity::Movie { tmdb } if tmdb > 0 => request
                        .query(&[("type", "movie")])
                        .query(&[("tmdb_id", tmdb)]),
                    SubtitleIdentity::ImdbMovie { imdb } if imdb > 0 => request
                        .query(&[("type", "movie")])
                        .query(&[("imdb_id", imdb)]),
                    SubtitleIdentity::Episode {
                        series,
                        season,
                        episode,
                    }
                    | SubtitleIdentity::ImdbEpisode {
                        series,
                        season,
                        episode,
                    } if series > 0 && episode > 0 => {
                        let key = if matches!(identity, SubtitleIdentity::Episode { .. }) {
                            "parent_tmdb_id"
                        } else {
                            "parent_imdb_id"
                        };
                        request.query(&[("type", "episode")]).query(&[
                            (key, series),
                            ("season_number", u64::from(season)),
                            ("episode_number", u64::from(episode)),
                        ])
                    }
                    _ => return Err(Reply::Unavailable),
                };
                if let Some(hash) = &moviehash {
                    request = request.query(&[("moviehash", hash)]);
                }
                let result = self.call(auth(request), false).await?;
                let mut candidates = Vec::new();
                for item in result["data"]
                    .as_array()
                    .ok_or(Reply::Unavailable)?
                    .iter()
                    .take(50)
                {
                    let a = &item["attributes"];
                    let feature = &a["feature_details"];
                    let matches = match identity {
                        SubtitleIdentity::Movie { tmdb } => {
                            feature["feature_type"] == "Movie" && feature["tmdb_id"] == tmdb
                        }
                        SubtitleIdentity::ImdbMovie { imdb } => {
                            feature["feature_type"] == "Movie" && feature["imdb_id"] == imdb
                        }
                        SubtitleIdentity::Episode {
                            series,
                            season,
                            episode,
                        }
                        | SubtitleIdentity::ImdbEpisode {
                            series,
                            season,
                            episode,
                        } => {
                            let key = if matches!(identity, SubtitleIdentity::Episode { .. }) {
                                "parent_tmdb_id"
                            } else {
                                "parent_imdb_id"
                            };
                            feature["feature_type"] == "Episode"
                                && feature[key] == series
                                && feature["season_number"] == season
                                && feature["episode_number"] == episode
                        }
                    };
                    if !matches
                        || a["language"] != language
                        || a["hearing_impaired"] != hearing_impaired
                        || a["foreign_parts_only"] != forced
                        || a["files"].as_array().is_none_or(|f| f.len() != 1)
                    {
                        continue;
                    }
                    let Some(file) = a["files"][0]["file_id"].as_u64().filter(|id| *id > 0) else {
                        continue;
                    };
                    let choice = Uuid::new_v4();
                    if self.choices.len() >= 512 {
                        self.choices.pop_front();
                    }
                    self.choices.push_back((
                        choice,
                        file,
                        Instant::now() + Duration::from_secs(300),
                    ));
                    candidates.push(SubtitleCandidate {
                        choice,
                        release: a["release"]
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .filter(|c| c.is_alphanumeric() || " ._-()".contains(*c))
                            .take(72)
                            .collect(),
                        fingerprint: moviehash.is_some() && a["moviehash_match"] == true,
                        trusted: a["from_trusted"] == true,
                        downloads: a["download_count"].as_u64().unwrap_or_default(),
                    });
                }
                candidates
                    .sort_by_key(|c| std::cmp::Reverse((c.fingerprint, c.trusted, c.downloads)));
                candidates.truncate(12);
                Ok(Reply::Matches { candidates })
            }
            Request::Acquire { choice } => {
                let index = self
                    .choices
                    .iter()
                    .position(|(id, _, _)| *id == choice)
                    .ok_or(Reply::Expired)?;
                let (_, file, _) = self.choices.remove(index).ok_or(Reply::Expired)?;
                let request = json_post(
                    &format!("{base}/download"),
                    json!({"file_id":file, "sub_format":"srt"}),
                );
                let result = self.call(auth(request), false).await?;
                let remaining = result["remaining"].as_u64().and_then(|v| v.try_into().ok());
                if remaining == Some(0) {
                    self.quota = Some(Instant::now() + Duration::from_secs(reset_in(&result)));
                }
                let url = Url::parse(result["link"].as_str().ok_or(Reply::Unavailable)?)
                    .map_err(|_| Reply::Unavailable)?;
                if url.scheme() != "https"
                    || url.host_str() != Some("www.opensubtitles.com")
                    || !url.path().starts_with("/download/")
                    || url.port().is_some()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(Reply::InvalidSubtitle);
                }
                // The temporary link carries its own authorization. Never forward API credentials.
                let response = config
                    .http
                    .get(url)
                    .send()
                    .await
                    .map_err(|_| Reply::Unavailable)?;
                if !response.status().is_success() {
                    return Err(Reply::Unavailable);
                }
                let srt = String::from_utf8(bytes(response, 524_288).await?)
                    .map_err(|_| Reply::InvalidSubtitle)?;
                if srt.contains('\0') || !srt.contains(" --> ") || srt.starts_with("PK") {
                    return Err(Reply::InvalidSubtitle);
                }
                Ok(Reply::Downloaded { srt, remaining })
            }
        }
    }
}
