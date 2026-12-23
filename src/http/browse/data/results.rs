//! Suggestions, the first catalogue page and nearby scroll requests can all
//! ask for the same search. Share a bounded window of ranked identities.
//! Tile details and artwork still come from the current publication.
use crate::{
    archive::ClickHouse,
    catalog::search::{Page, Query, Row},
    musicbrainz::Mirror,
};
use anyhow::Result;
use lru::LruCache;
use std::{
    num::NonZeroUsize,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;
use uuid::Uuid;

const WINDOW: i64 = 192;
const TTL: Duration = Duration::from_secs(60);

#[derive(Eq, Hash, PartialEq)]
struct Key {
    term: String,
    group: String,
    sort: String,
    day: u64,
    series: Vec<Uuid>,
    catalog: u64,
    mirror: u64,
}

type Shared = Arc<OnceCell<(Instant, Page<Row>)>>;
static RECENT: LazyLock<Mutex<LruCache<Key, Shared>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(32).unwrap())));

fn entry(key: Key) -> Shared {
    let mut recent = RECENT.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(cell) = recent.get(&key)
        && cell.get().is_none_or(|(time, _)| time.elapsed() < TTL)
    {
        return cell.clone();
    }
    let cell = Arc::new(OnceCell::new());
    recent.put(key, cell.clone());
    cell
}

pub(super) async fn page(
    db: &ClickHouse,
    mut query: Query<'_>,
    mirror: Option<&Mirror>,
) -> Result<Page<Row>> {
    // Cache ranked IDs only. Every filter that can affect this window
    // is part of the key. A new publication or UTC day invalidates it.
    if !query.browse
        || !query.provider.is_empty()
        || !query.genre.is_empty()
        || query.offset > WINDOW - query.limit
        || !matches!(query.group, "" | "music" | "people" | "collections")
        || (query.group.is_empty() && query.q.is_empty())
    {
        return query.page(db, mirror).await;
    }
    // Any publication moves the head of the change feed.
    let catalog = if crate::catalog::served::ON {
        sqlx::query_scalar::<_, i64>("SELECT head FROM stream")
            .fetch_one(crate::catalog::served::pool()?)
            .await?
            .to_string()
    } else {
        db.query(
            "SELECT max(version) FROM heya_visible FORMAT TabSeparated",
            &[],
            vec![],
        )
        .await?
    };
    let cell = entry(Key {
        term: query.q.to_lowercase(),
        group: query.group.to_owned(),
        sort: query.sort.to_owned(),
        day: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            / 86400,
        series: query.series.to_vec(),
        catalog: catalog.trim().parse()?,
        mirror: mirror.map_or(0, |m| m.version),
    });
    let (start, count) = (query.offset as usize, query.limit as usize);
    query.offset = 0;
    query.limit = WINDOW;
    let (_, rows) = cell
        .get_or_try_init(|| async {
            let page = query.page(db, mirror).await?;
            Ok::<_, anyhow::Error>((Instant::now(), page))
        })
        .await?;
    Ok(Page {
        data: rows.data.iter().skip(start).take(count).cloned().collect(),
        total: rows.total,
    })
}
