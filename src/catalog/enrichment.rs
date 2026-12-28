//! Fill gaps on the requested record only. What was already asked, including
//! misses and failures, belongs to refresh and retry, never to a page view.
use super::{
    lookup::{self, Item},
    model::Link,
};
use crate::{movies::SourceKey, sources};
use anyhow::Result;
use lru::LruCache;
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    num::NonZeroUsize,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// The same for a public ID.
pub(crate) async fn on_read(pool: &PgPool, id: Uuid) {
    let item: sqlx::Result<Option<i32>> = sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1")
        .bind(id)
        .fetch_optional(pool)
        .await;
    match item {
        Ok(Some(item)) => on_read_item(pool, item),
        Ok(None) => {}
        Err(error) => tracing::warn!(%id,%error,"could not schedule provider enrichment"),
    }
}

/// Items looked at lately. Their gaps were queued, so a list that is read page
/// by page asks once.
const REMEMBERED: Duration = Duration::from_secs(600);
static SEEN: LazyLock<Mutex<LruCache<i32, Instant>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(50_000).unwrap())));
/// Readers never wait for this, and it leaves the connections to them.
static WORKERS: Semaphore = Semaphore::const_new(4);

/// Queue what is missing of an item, after the answer to the reader.
pub(crate) fn on_read_item(pool: &PgPool, item: i32) {
    {
        let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.get(&item).is_some_and(|at| at.elapsed() < REMEMBERED) {
            return;
        }
        seen.put(item, Instant::now());
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        let _turn = WORKERS.acquire().await;
        if let Err(error) = schedule(&pool, item).await {
            tracing::warn!(item,%error,"could not schedule provider enrichment");
        }
    });
}

async fn schedule(pool: &PgPool, item: i32) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let queued = plan(&mut tx, item).await?;
    tx.commit().await?;
    Ok(queued)
}

/// The Discogs ID that an artist's MusicBrainz addresses name, unless another
/// record has it. Discogs often has the only text about an artist.
async fn discogs_address(
    tx: &mut Transaction<'_, Postgres>,
    artist: i32,
) -> Result<Option<String>> {
    let addresses: Vec<(String, String)> = sqlx::query_as(
        "SELECT url,type FROM websites
         WHERE item_id=$1 AND provider='musicbrainz' AND type='discogs' AND NOT ended",
    )
    .bind(artist)
    .fetch_all(&mut **tx)
    .await?;
    let links: Vec<Link> = addresses
        .into_iter()
        .map(|(title, role)| Link {
            relation: "url".into(),
            title,
            role: Some(role),
            ..Default::default()
        })
        .collect();
    let Some(id) = super::music::crosswalks("artist", &links).remove("discogs") else {
        return Ok(None);
    };
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM external_ids
         WHERE kind='artist' AND provider='discogs' AND value=$1 AND item_id<>$2)",
    )
    .bind(&id)
    .bind(artist)
    .fetch_one(&mut **tx)
    .await?;
    Ok((!taken).then_some(id))
}

/// The sections of an item that no source covers yet, at providers that a
/// worker asks.
async fn gaps(tx: &mut Transaction<'_, Postgres>, item: &Item) -> Result<Vec<(String, SourceKey)>> {
    let various = crate::catalog::music::VARIOUS_ARTISTS.to_string();
    if !item.published || item.kind == "artist" && item.ids.get("musicbrainz") == Some(&various) {
        return Ok(Vec::new());
    }
    let mut ids = item.ids.clone();
    if item.kind == "artist"
        && !ids.contains_key("discogs")
        && let Some(id) = discogs_address(tx, item.id).await?
    {
        ids.insert("discogs".into(), id);
    }
    let mut wanted: Vec<(String, SourceKey)> = lookup::automatic(&item.api_kind, &ids)
        .into_iter()
        // Last.fm has a monthly budget, far below one read for every record
        // that someone looks at. It is asked only by name.
        .filter(|(_, key)| !matches!(key.provider.as_str(), "musicbrainz" | "lastfm"))
        .map(|(section, key)| (section.to_owned(), key))
        .collect();
    // A worker can gain credentials after a mapping was read. Its cours are
    // asked for when the series is next opened.
    if item.api_kind == "anime"
        && let Some(tvdb) = item.ids.get("tvdb")
    {
        let lists = SourceKey::new("anime_lists", "anime", tvdb, "und");
        if let Some(status) = sources::status(tx, &lists).await?
            && let Some(body) = sources::body(tx, status.id).await?
            && let crate::movies::Outcome::Found(payload) = crate::movies::answered(&body, &lists)
        {
            for link in payload.facts.links.iter().filter(|l| l.relation == "cour") {
                for (scheme, external) in &link.external_ids {
                    let section = format!("{scheme}:{external}");
                    if let Some(key) = super::anime_sources::scoped(&payload.facts, tvdb, &section)
                        && !wanted.iter().any(|(s, _)| *s == section)
                    {
                        wanted.push((section, key));
                    }
                }
            }
        }
    }
    let keys: Vec<&SourceKey> = wanted.iter().map(|w| &w.1).collect();
    let open = sources::unasked(tx, &keys).await?;
    let mut open = open.into_iter().peekable();
    Ok(wanted
        .into_iter()
        .enumerate()
        .filter(|(i, _)| open.next_if_eq(i).is_some())
        .map(|(_, gap)| gap)
        .collect())
}

/// Queue the gaps of an item behind everything that somebody waits for.
pub(crate) async fn plan(tx: &mut Transaction<'_, Postgres>, item: i32) -> Result<u64> {
    let item = lookup::item(tx, item).await?;
    let gaps = gaps(tx, &item).await?;
    let keys: Vec<&SourceKey> = gaps.iter().map(|g| &g.1).collect();
    sources::queue(tx, item.id, &keys).await?;
    if item.published {
        super::more::plan(tx, item.id).await?;
    }
    Ok(keys.len() as u64 + seasons(tx, &item).await?)
}

/// The page of a season or an episode by its place at TMDB.
fn page(kind: &str, order: String) -> Option<SourceKey> {
    let ids = [("tmdb_order".to_owned(), order)].into_iter().collect();
    let mut sections = lookup::automatic(kind, &ids).into_iter();
    Some(sections.find(|(section, _)| *section == "detail")?.1)
}

/// Queue TMDB's own pages of these episodes. Only they name IDs of others.
pub(super) async fn episodes(tx: &mut Transaction<'_, Postgres>, wanted: &[i32]) -> Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let open: Vec<(i32, bool, String)> = sqlx::query_as(
        "SELECT e.item_id,w.anime,x.value FROM episodes e
         JOIN seasons s ON s.item_id=e.season_id JOIN shows w ON w.item_id=s.show_id
         JOIN external_ids x ON x.item_id=e.item_id AND x.provider='tmdb_order'
         WHERE e.item_id=ANY($1) AND NOT EXISTS (SELECT FROM sources q
           WHERE q.provider='tmdb' AND q.section IN ('episode','anime_episode') AND q.key=x.value)
         ORDER BY x.value",
    )
    .bind(wanted)
    .fetch_all(&mut **tx)
    .await?;
    for (episode, anime, order) in open {
        let kind = if anime { "anime_episode" } else { "episode" };
        if let Some(key) = page(kind, order) {
            sources::queue(tx, episode, &[&key]).await?;
        }
    }
    Ok(())
}

/// Queue the page of every season that the record of a series names. Only that
/// page lists the episodes, so a season does not wait until somebody opens it.
async fn seasons(tx: &mut Transaction<'_, Postgres>, series: &Item) -> Result<u64> {
    let kind = match series.api_kind.as_str() {
        "tv" => "season",
        "anime" => "anime_season",
        _ => return Ok(0),
    };
    if !series.published {
        return Ok(0);
    }
    // A series that changed its kind has pages under the former one.
    let named: Vec<(i32, String)> = sqlx::query_as(
        "SELECT s.item_id,x.value FROM seasons s
         JOIN external_ids x ON x.item_id=s.item_id AND x.provider='tmdb_order'
         WHERE s.show_id=$1 AND NOT EXISTS (SELECT FROM sources q
           WHERE q.item_id=s.item_id AND q.provider='tmdb'
             AND q.section IN ('season','anime_season') AND q.key=x.value)
         ORDER BY s.number,x.value",
    )
    .bind(series.id)
    .fetch_all(&mut **tx)
    .await?;
    let pages: Vec<(i32, SourceKey)> = named
        .into_iter()
        .filter_map(|(season, order)| Some((season, page(kind, order)?)))
        .collect();
    let keys: Vec<&SourceKey> = pages.iter().map(|p| &p.1).collect();
    let open = sources::unasked(tx, &keys).await?;
    for &page in &open {
        sources::queue(tx, pages[page].0, &[keys[page]]).await?;
    }
    Ok(open.len() as u64)
}

/// Walk the items that have answers, in stable batches. A name that is only
/// mentioned never enters the queue.
pub(super) async fn backfill(pool: &PgPool, only: Option<Uuid>) -> Result<serde_json::Value> {
    let mut after = 0;
    let [mut checked, mut queued] = [0u64; 2];
    loop {
        let ids: Vec<i32> = sqlx::query_scalar(concat!(
            "SELECT DISTINCT s.item_id FROM sources s JOIN items i ON i.id=s.item_id
                 WHERE s.item_id>$1 AND ",
            crate::sources::has_answer!("s"),
            " AND ($2::uuid IS NULL OR i.uuid=$2)
                 ORDER BY s.item_id LIMIT 256"
        ))
        .bind(after)
        .bind(only)
        .fetch_all(pool)
        .await?;
        let Some(last) = ids.last() else { break };
        after = *last;
        for id in ids {
            queued += schedule(pool, id).await?;
            checked += 1;
        }
    }
    Ok(serde_json::json!({"checked":checked,"queued":queued}))
}
