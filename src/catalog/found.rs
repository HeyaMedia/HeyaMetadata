//! Search the providers when our own records have no match. What TMDB returns
//! is kept as named items, so a later search finds it whatever its wording.
//! Full records are fetched only when somebody opens or selects one.
use super::candidates::Query;
use crate::movies::{self, Admission, SourceKey};
use anyhow::Result;
use riverqueue::Client;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// Kinds to ask for when a search names none.
pub const GENERAL: [&str; 5] = ["movie", "tv", "person", "artist", "release_group"];

/// The source that searches a kind by title. Books have none.
pub(super) fn key(kind: &str, query: &Query, lang: &str) -> Result<Option<SourceKey>> {
    let provider = match kind {
        "movie" | "tv" | "person" | "anime" => "tmdb",
        kind if super::music::endpoint(kind).is_some() => "musicbrainz",
        _ => return Ok(None),
    };
    Ok(Some(SourceKey::new(
        provider,
        &format!("search_{kind}"),
        &serde_json::to_string(query)?,
        lang,
    )))
}

pub struct Ask<'a> {
    pub query: &'a str,
    pub kinds: &'a [&'a str],
    pub year: Option<i32>,
    pub language: &'a str,
}

/// How far the providers got.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Complete,
    /// The worker finishes the search. A later search finds its results.
    Running,
    /// A provider refused, failed or is paused. This is not an empty answer.
    Unavailable,
}

/// Ask the providers and wait a moment for their answers. MusicBrainz is our
/// own copy, which the search itself already covers.
pub async fn outside(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    ask: &Ask<'_>,
    wait: Duration,
) -> Result<Progress> {
    let mut waiting = Vec::new();
    let mut progress = Progress::Complete;
    for kind in ask.kinds {
        let query = Query::text(ask.query, ask.year, None);
        let Some(key) = key(kind, &query, ask.language)?.filter(|k| k.provider != "musicbrainz")
        else {
            continue;
        };
        match movies::admit(pool, jobs, actor, &key, None, false, None).await? {
            Admission::Pending(_) => waiting.push(key),
            Admission::Fresh | Admission::Missing => {}
            _ => progress = Progress::Unavailable,
        }
    }
    let started = tokio::time::Instant::now();
    loop {
        let mut left = Vec::new();
        for key in waiting {
            let mut conn = pool.acquire().await?;
            match crate::sources::status(&mut conn, &key).await? {
                Some(s) if matches!(s.state.as_str(), "waiting" | "running") => left.push(key),
                Some(s) if s.state == "failed" => progress = Progress::Unavailable,
                _ => {}
            }
        }
        if left.is_empty() {
            return Ok(progress);
        }
        if started.elapsed() >= wait {
            return Ok(Progress::Running);
        }
        waiting = left;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
