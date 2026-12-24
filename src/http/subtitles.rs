//! Opt-in, installation-private OpenSubtitles access. No background work or retries.
use std::{
    collections::VecDeque,
    env,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime},
};

use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use heya_metadata_api::subtitles::{
    SubtitleAccount, SubtitleCandidate, SubtitleIdentity, SubtitleReply as Reply,
    SubtitleRequest as Request,
};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::shared::{Actor, authenticated};
use crate::response_body;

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
        .api_route(
            "/v1/subtitles/account",
            get_with(account, |op| {
                authenticated("Subtitles", op)
                    .id("subtitleAccount")
                    .summary("Check the OpenSubtitles sign-in and its remaining downloads")
                    .response::<200, Json<SubtitleAccount>>()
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
    /// When the download count starts again, from the last answer that said so.
    reset: Option<Instant>,
    /// The last account check, so that repeated checks do not reach OpenSubtitles.
    account: Option<(Instant, SubtitleAccount)>,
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

const ACCOUNT_KEPT: Duration = Duration::from_secs(300);

async fn account(Actor(id): Actor) -> Response {
    let result = match CONFIG.as_ref() {
        Some(config) if config.installation == id => {
            let checked = match PROVIDER.try_lock() {
                Ok(mut provider) => {
                    tokio::time::timeout(Duration::from_secs(9), provider.account(config))
                        .await
                        .unwrap_or_else(|_| failed("unavailable"))
                }
                Err(_) => failed("limited"),
            };
            SubtitleAccount {
                configured: true,
                ..checked
            }
        }
        _ => SubtitleAccount::default(),
    };
    ([("cache-control", "private, no-store")], Json(result)).into_response()
}

fn failed(code: &str) -> SubtitleAccount {
    SubtitleAccount {
        error: Some(code.into()),
        ..SubtitleAccount::default()
    }
}

fn json_post(config: &Config, url: &str, body: Value) -> RequestBuilder {
    config
        .http
        .post(url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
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

async fn bytes(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Reply> {
    response_body::read(response, limit)
        .await
        .map_err(|error| match error {
            response_body::Error::TooLarge => Reply::InvalidSubtitle,
            response_body::Error::Read(_) => Reply::Unavailable,
        })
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

    /// Signs in unless the kept sign-in still holds.
    async fn sign_in(&mut self, config: &Config) -> Result<(), Reply> {
        if self
            .login
            .as_ref()
            .is_some_and(|session| session.until > Instant::now())
        {
            return Ok(());
        }
        let request = json_post(
            config,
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
        Ok(())
    }

    async fn account(&mut self, config: &Config) -> SubtitleAccount {
        let kept = self
            .account
            .as_ref()
            .filter(|(at, _)| at.elapsed() < ACCOUNT_KEPT)
            .map(|(_, answer)| answer.clone());
        let mut answer = match kept {
            Some(answer) => answer,
            None => {
                let answer = match self.downloads_left(config).await {
                    Ok(downloads_left) => SubtitleAccount {
                        working: true,
                        downloads_left,
                        ..SubtitleAccount::default()
                    },
                    // Our own pacing is not an answer to keep.
                    Err(Reply::Limited { .. }) => return failed("limited"),
                    Err(Reply::CredentialsRejected) => failed("credentials_rejected"),
                    Err(_) => failed("unavailable"),
                };
                self.account = Some((Instant::now(), answer.clone()));
                answer
            }
        };
        if delay(self.quota).is_some() {
            answer.downloads_left = Some(0);
        }
        answer.reset_seconds = delay(self.quota).or_else(|| delay(self.reset));
        answer
    }

    async fn downloads_left(&mut self, config: &Config) -> Result<Option<u32>, Reply> {
        if self.rejected {
            return Err(Reply::CredentialsRejected);
        }
        if let Some(retry_seconds) = delay(self.next) {
            return Err(Reply::Limited { retry_seconds });
        }
        self.sign_in(config).await?;
        let login = self.login.as_ref().ok_or(Reply::Unavailable)?;
        let request = config
            .http
            .get(format!("https://{}/api/v1/infos/user", login.host))
            .header("Api-Key", &config.key)
            .bearer_auth(&login.token);
        let info = self.call(request, false).await?;
        let data = &info["data"];
        if data["reset_time"].is_string() {
            self.reset = Some(Instant::now() + Duration::from_secs(reset_in(data)));
        }
        Ok(data["remaining_downloads"]
            .as_u64()
            .and_then(|v| v.try_into().ok()))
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
        self.sign_in(config).await?;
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
                    config,
                    &format!("{base}/download"),
                    json!({"file_id":file, "sub_format":"srt"}),
                );
                let result = self.call(auth(request), false).await?;
                let remaining = result["remaining"].as_u64().and_then(|v| v.try_into().ok());
                if result["reset_time"].is_string() {
                    self.reset = Some(Instant::now() + Duration::from_secs(reset_in(&result)));
                }
                // The kept account check counted one download more.
                self.account = None;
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
