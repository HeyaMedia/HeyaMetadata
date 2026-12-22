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
use reqwest::{Client, StatusCode};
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
    // Share the provider's pace with the workers. Do not queue far ahead.
    let wait: Result<Option<i64>, _> = sqlx::query_scalar(
        "UPDATE provider_gate
         SET next_start=greatest(next_start,clock_timestamp())+interval_ms*interval '1 millisecond'
         WHERE provider='lrclib' AND NOT paused
           AND next_start<=clock_timestamp()+interval '2 seconds'
           AND coalesce(blocked_until<=clock_timestamp(),true)
         RETURNING greatest(0,ceil(extract(epoch FROM next_start-clock_timestamp())*1000)
             -interval_ms)::bigint",
    )
    .fetch_optional(pool)
    .await;
    match wait {
        Ok(Some(ms)) => tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await,
        Ok(None) => return Reply::Busy { retry_seconds: 5 },
        Err(_) => return Reply::Unavailable,
    }
    let origin = fixture.unwrap_or_else(|| "https://lrclib.net".into());
    // The exact lookup needs an album. Without one, search and compare.
    let (title, artist) = (plain(&song.title), plain(&song.artist));
    let request = match album {
        Some(album) => client.get(format!("{origin}/api/get")).query(&[
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
            ("album_name", &plain(album)),
            ("duration", &seconds.to_string()),
        ]),
        None => client.get(format!("{origin}/api/search")).query(&[
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
        ]),
    };
    let Ok(response) = request.send().await else {
        return Reply::Unavailable;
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
            "UPDATE provider_gate
             SET next_start=greatest(next_start,clock_timestamp()+make_interval(secs=>$1))
             WHERE provider='lrclib'",
        )
        .bind(delay as f64)
        .execute(pool)
        .await;
        return Reply::Busy {
            retry_seconds: delay,
        };
    }
    let found = if status == StatusCode::NOT_FOUND {
        None
    } else if status.is_success() {
        let Ok(body) = response_body::read(response, LIMIT).await else {
            return Reply::Unavailable;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&body) else {
            return Reply::Unavailable;
        };
        match value {
            Value::Array(rows) => choose(&rows, song, album),
            row => choose(std::slice::from_ref(&row), song, album),
        }
    } else {
        return Reply::Unavailable;
    };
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

/// The record with the same artist, title, album and length. No match is
/// better than the words of another song.
fn choose(rows: &[Value], song: &Request, album: Option<&str>) -> Option<Reply> {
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
            let (synced, plain) = (text(&row["syncedLyrics"]), text(&row["plainLyrics"]));
            let instrumental = row["instrumental"].as_bool() == Some(true);
            if off > LENGTH_SLACK || (!instrumental && synced.is_none() && plain.is_none()) {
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
