//! LRCLIB lyrics for one song, asked when a listener opens them. The text goes
//! to the caller and is not stored here. Misses are remembered for a day.
use std::{
    collections::HashMap,
    env,
    sync::LazyLock,
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::post_with};
use axum::{Json, extract::DefaultBodyLimit, extract::State};
use heya_metadata_api::{LyricsReply as Reply, LyricsRequest as Request};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

use super::shared::{Actor, authenticated};
use crate::response_body;

const REMEMBER: Duration = Duration::from_secs(24 * 3600);
const REMEMBERED: usize = 20_000;
const LIMIT: usize = 1024 * 1024;
/// The most two lengths of one recording differ by.
const LENGTH_SLACK: f64 = 2.5;
/// A record of another album must be closer.
const OTHER_ALBUM_SLACK: f64 = 2.0;
/// Words that set one version of a song apart from another.
const VERSIONS: [&str; 5] = ["live", "remix", "instrumental", "cover", "karaoke"];

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .user_agent("MetadataClient/1.0")
        .timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .ok()
});
static MISSES: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/lyrics",
            post_with(lyrics, |op| {
                authenticated("Lyrics", op)
                    .id("lyrics")
                    .summary("Find the lyrics of one song by artist, title, album and length")
                    .response::<200, Json<Reply>>()
            }),
        )
        .layer(DefaultBodyLimit::max(4096))
}

async fn lyrics(_: Actor, State(pool): State<PgPool>, Json(song): Json<Request>) -> Json<Reply> {
    Json(find(&pool, &song).await)
}

/// Tags often carry typographic hyphens and apostrophes. The provider's
/// records mostly use the keyboard ones.
fn plain(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(
            ['\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2212}'],
            "-",
        )
}

/// Text as compared: one Unicode form, lower case and single spaces.
fn fold(text: &str) -> String {
    plain(text)
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn enabled() -> bool {
    env::var("HEYA_METADATA_ENABLED")
        .is_ok_and(|list| list.split(',').any(|name| name.trim() == "lrclib"))
}

async fn find(pool: &PgPool, song: &Request) -> Reply {
    let fits = |text: &str| !text.trim().is_empty() && text.len() <= 512;
    let album = song.album.as_deref().filter(|album| fits(album));
    if !fits(&song.artist)
        || !fits(&song.title)
        || !(1_000..=14_400_000).contains(&song.duration_ms)
    {
        return Reply::Missing;
    }
    let fixture = env::var("HEYA_METADATA_FIXTURE_ORIGIN").ok();
    let Some(client) = CLIENT.as_ref().filter(|_| fixture.is_some() || enabled()) else {
        return Reply::Disabled;
    };
    let seconds = (song.duration_ms + 500) / 1000;
    let key: [u8; 32] = Sha256::digest(
        format!(
            "{}\0{}\0{}\0{seconds}",
            fold(&song.artist),
            fold(&song.title),
            fold(album.unwrap_or_default())
        )
        .as_bytes(),
    )
    .into();
    if MISSES
        .lock()
        .await
        .get(&key)
        .is_some_and(|at| at.elapsed() < REMEMBER)
    {
        return Reply::Missing;
    }
    let origin = fixture.unwrap_or_else(|| "https://lrclib.net".into());
    let (title, artist) = (plain(&song.title), plain(&song.artist));
    let search = || {
        client.get(format!("{origin}/api/search")).query(&[
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
        ])
    };
    // The exact lookup needs an album. Without one, search and compare.
    let first = match album {
        Some(album) => client.get(format!("{origin}/api/get")).query(&[
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
            ("album_name", &plain(album)),
            ("duration", &seconds.to_string()),
        ]),
        None => search(),
    };
    let mut found = match ask(pool, first).await {
        Ok(rows) => choose(&rows, song, album, LENGTH_SLACK),
        Err(reply) => return reply,
    };
    // The provider may hold the song under another album only.
    if found.is_none() && album.is_some() {
        found = match ask(pool, search()).await {
            Ok(rows) => choose(&same_version(rows, song), song, None, OTHER_ALBUM_SLACK),
            Err(reply) => return reply,
        };
    }
    if let Some(found) = found {
        return found;
    }
    let mut misses = MISSES.lock().await;
    if misses.len() >= REMEMBERED {
        misses.retain(|_, at| at.elapsed() < REMEMBER);
        if misses.len() >= REMEMBERED {
            misses.clear();
        }
    }
    misses.insert(key, Instant::now());
    Reply::Missing
}

/// The rows that name no version of the song which ours does not name.
fn same_version(rows: Vec<Value>, song: &Request) -> Vec<Value> {
    let words = |text: &str| {
        fold(text)
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| VERSIONS.contains(word))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let ours = words(&format!(
        "{} {}",
        song.title,
        song.album.as_deref().unwrap_or_default()
    ));
    rows.into_iter()
        .filter(|row| {
            // Another album can hold the song without its singer.
            if row["instrumental"].as_bool() == Some(true) {
                return false;
            }
            let theirs = format!(
                "{} {}",
                row["trackName"].as_str().unwrap_or_default(),
                row["albumName"].as_str().unwrap_or_default()
            );
            words(&theirs).iter().all(|word| ours.contains(word))
        })
        .collect()
}

/// One request at the provider's pace. No record is an empty list.
async fn ask(pool: &PgPool, request: RequestBuilder) -> Result<Vec<Value>, Reply> {
    // Share the pace with the workers. Do not queue far ahead.
    let wait: Result<Option<i64>, _> = sqlx::query_scalar(
        "UPDATE providers
         SET next_start_at=greatest(next_start_at,clock_timestamp())+interval_ms*interval '1 millisecond'
         WHERE provider='lrclib' AND NOT paused
           AND next_start_at<=clock_timestamp()+interval '2 seconds'
           AND coalesce(blocked_until<=clock_timestamp(),true)
         RETURNING greatest(0,ceil(extract(epoch FROM next_start_at-clock_timestamp())*1000)
             -interval_ms)::bigint",
    )
    .fetch_optional(pool)
    .await;
    match wait {
        Ok(Some(ms)) => tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await,
        Ok(None) => return Err(Reply::Busy { retry_seconds: 5 }),
        Err(_) => return Err(Reply::Unavailable),
    }
    let Ok(response) = request.send().await else {
        return Err(Reply::Unavailable);
    };
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        let delay = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .unwrap_or(60)
            .clamp(1, 3600);
        let _ = sqlx::query(
            "UPDATE providers
             SET next_start_at=greatest(next_start_at,clock_timestamp()+make_interval(secs=>$1))
             WHERE provider='lrclib'",
        )
        .bind(delay as f64)
        .execute(pool)
        .await;
        return Err(Reply::Busy {
            retry_seconds: delay,
        });
    }
    if status == StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !status.is_success() {
        return Err(Reply::Unavailable);
    }
    let Ok(body) = response_body::read(response, LIMIT).await else {
        return Err(Reply::Unavailable);
    };
    match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Array(rows)) => Ok(rows),
        Ok(row) => Ok(vec![row]),
        Err(_) => Err(Reply::Unavailable),
    }
}

/// Whether plain text opens with the heading of something else: a page about a
/// soundtrack, or another artist and title.
fn other_heading(text: &str, song: &Request) -> bool {
    let (artist, title) = (fold(&song.artist), fold(&song.title));
    let ours = |part: &str| part == artist || part == title;
    text.lines()
        .map(fold)
        .filter(|line| !line.is_empty())
        .take(2)
        .enumerate()
        .any(|(number, line)| {
            line.contains("soundtrack")
                || line == "miscellaneous"
                || line
                    .strip_prefix("artist:")
                    .is_some_and(|v| v.trim() != artist)
                || line
                    .strip_prefix("title:")
                    .is_some_and(|v| v.trim() != title)
                || (number == 0
                    && [" - ", " / "]
                        .iter()
                        .filter_map(|dash| line.split_once(dash))
                        .any(|(a, b)| ours(a) != ours(b)))
        })
}

/// The record with the same artist, title, album and length. No match is
/// better than the words of another song.
fn choose(rows: &[Value], song: &Request, album: Option<&str>, slack: f64) -> Option<Reply> {
    let same = |value: &Value, wanted: &str| {
        value
            .as_str()
            .is_some_and(|value| fold(value) == fold(wanted))
    };
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    };
    let seconds = song.duration_ms as f64 / 1000.0;
    rows.iter()
        .filter(|row| {
            same(&row["trackName"], &song.title)
                && same(&row["artistName"], &song.artist)
                && album.is_none_or(|album| same(&row["albumName"], album))
        })
        .filter_map(|row| {
            let off = (row["duration"].as_f64()? - seconds).abs();
            let synced = text(&row["syncedLyrics"]);
            let plain = text(&row["plainLyrics"]).filter(|text| !other_heading(text, song));
            let instrumental = row["instrumental"].as_bool() == Some(true);
            if off > slack || (!instrumental && synced.is_none() && plain.is_none()) {
                return None;
            }
            // Words beat an instrumental mark, and synced words beat plain.
            let rank = match (&synced, &plain) {
                (Some(_), _) => 0,
                (None, Some(_)) => 1,
                _ => 2,
            };
            Some((
                (rank, (off * 1000.0) as u64),
                Reply::Found {
                    source: "lrclib".into(),
                    id: row["id"].as_u64()?.to_string(),
                    instrumental: instrumental && rank == 2,
                    synced,
                    plain,
                },
            ))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, reply)| reply)
}
