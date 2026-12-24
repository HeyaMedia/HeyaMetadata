//! Keeps the orders in the database, and asks for the titles that are missing.

use super::{
    pack,
    resolve::{self, Item, NotRead, Resolved, Target},
    source::{self, Packs},
};
use crate::{catalog::lookup, items, movies::SourceKey, sources};
use anyhow::{Context, Result};
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// Where the packs are kept, among the other answers of providers.
const SECTION: &str = "viewing_orders";
const KEY: &str = "packs";
/// Where the checksum of our own files is kept, to tell when they change.
const OWN_KEY: &str = "own";
/// How soon to look again while asked titles are waiting.
const SOON_MINUTES: i32 = 1;
/// A run this long after the last full one is full again.
const FULL: Duration = Duration::from_secs(50 * 60);
/// Runs without anything waiting before a franchise is left to the next full
/// run: a title can be read between its resolving and the look at its request.
const GRACE: u8 = 2;

/// The franchises with asked titles that are waiting, and when all were last
/// done. A new process starts with a full run.
#[derive(Default)]
struct Waiting {
    franchises: HashMap<String, u8>,
    full: Option<Instant>,
}
static WAITING: LazyLock<Mutex<Waiting>> = LazyLock::new(Default::default);
const LANGUAGE: &str = "en-US";

/// Titles that have been logged, as left out or as taken on their IDs.
static LOGGED: LazyLock<Mutex<HashSet<(String, String, String)>>> = LazyLock::new(Default::default);

/// The kept packs, and whether it is time to look for newer ones.
async fn kept(pool: &PgPool) -> Result<(Option<Packs>, bool)> {
    let row: Option<(i32, bool)> = sqlx::query_as(
        "SELECT id,coalesce(checked_at<now()-interval '23 hours',true) FROM sources
         WHERE provider='github' AND section=$1 AND key=$2",
    )
    .bind(SECTION)
    .bind(KEY)
    .fetch_optional(pool)
    .await?;
    let Some((id, due)) = row else {
        return Ok((None, true));
    };
    let packs = sources::body(&mut *pool.acquire().await?, id)
        .await?
        .and_then(|body| serde_json::from_slice(&body).ok());
    Ok((packs, due))
}

/// Remember a check, and the packs when they are new.
async fn keep(pool: &PgPool, packs: Option<&Packs>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let id = sources::request(&mut tx, None, "github", SECTION, KEY, "und").await?;
    if let Some(packs) = packs {
        sources::answer(&mut tx, id, &serde_json::to_vec(packs)?).await?;
    }
    sources::finish(&mut tx, id, sources::Finish::Ready).await?;
    tx.commit().await?;
    Ok(())
}

/// The packs to work from: newer ones once a day, else the kept ones.
async fn packs(pool: &PgPool) -> Result<Option<Packs>> {
    let (kept, due) = kept(pool).await?;
    let fixtures = std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some();
    if fixtures || (kept.is_some() && !due) {
        return Ok(kept);
    }
    match source::download(kept.as_ref().map(|packs| packs.commit.as_str())).await {
        Ok(newer) => {
            keep(pool, newer.as_ref()).await?;
            Ok(newer.or(kept))
        }
        Err(error) => {
            tracing::warn!("could not read the viewing order packs: {error:#}");
            Ok(kept)
        }
    }
}

type Row = (i32, i32, Option<i32>, Option<i32>);

/// An order as it is to be stored.
pub(crate) struct Written<'a> {
    pub name: &'a str,
    /// The default is at 0.
    pub position: i32,
    pub description: Option<String>,
    pub provider: &'a str,
    /// Position, item, first and last episode.
    pub rows: Vec<Row>,
}

/// Write what differs for one collection. A stored order that is not among
/// `orders` goes when `replaces` its provider. Returns the collection and
/// whether anything changed.
pub(crate) async fn write(
    pool: &PgPool,
    key: &str,
    name: &str,
    orders: &[Written<'_>],
    replaces: impl Fn(&str) -> bool,
) -> Result<(i32, bool)> {
    let mut tx = pool.begin().await?;
    let ids = [("heya", key)];
    let collection = items::find_or_create(&mut tx, "collection", name, &ids).await?;
    let mut changed = sqlx::query("UPDATE items SET title=$2 WHERE id=$1 AND title<>$2")
        .bind(collection)
        .bind(name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    let stored: Vec<(i32, String, i32, Option<String>, String)> = sqlx::query_as(
        "SELECT id,name,position,description,provider FROM viewing_orders
         WHERE collection_id=$1 FOR UPDATE",
    )
    .bind(collection)
    .fetch_all(&mut *tx)
    .await?;
    for order in orders {
        let known = stored.iter().find(|row| row.1 == order.name);
        let id = match known {
            Some((id, _, at, description, provider)) => {
                if (*at, description, provider.as_str())
                    != (order.position, &order.description, order.provider)
                {
                    sqlx::query(
                        "UPDATE viewing_orders SET position=$2,description=$3,provider=$4
                         WHERE id=$1",
                    )
                    .bind(id)
                    .bind(order.position)
                    .bind(&order.description)
                    .bind(order.provider)
                    .execute(&mut *tx)
                    .await?;
                    changed = true;
                }
                *id
            }
            None => {
                changed = true;
                sqlx::query_scalar(
                    "INSERT INTO viewing_orders(collection_id,position,name,description,provider)
                     VALUES($1,$2,$3,$4,$5) RETURNING id",
                )
                .bind(collection)
                .bind(order.position)
                .bind(order.name)
                .bind(&order.description)
                .bind(order.provider)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        changed |= items_of(&mut tx, id, &order.rows).await?;
    }
    let gone: Vec<i32> = stored
        .iter()
        .filter(|row| replaces(&row.4) && orders.iter().all(|o| o.name != row.1))
        .map(|row| row.0)
        .collect();
    if !gone.is_empty() {
        sqlx::query("DELETE FROM viewing_orders WHERE id=ANY($1)")
            .bind(&gone)
            .execute(&mut *tx)
            .await?;
        changed = true;
    }
    if changed {
        items::changed_many(&mut tx, &[collection]).await?;
    }
    tx.commit().await?;
    Ok((collection, changed))
}

/// Write what differs for one franchise. Returns whether anything did.
async fn store(pool: &PgPool, franchise: &Resolved) -> Result<bool> {
    let uuids: Vec<_> = franchise
        .orders
        .iter()
        .flat_map(|order| &order.entries)
        .filter_map(|entry| match entry.item {
            Target::Item(Item::Movie(id) | Item::Show(id) | Item::Season(id)) => Some(id),
            Target::NotRead(_) => None,
        })
        .collect();
    let numbers = items::by_uuid(&mut *pool.acquire().await?, &uuids).await?;
    let mut orders = Vec::with_capacity(franchise.orders.len());
    for order in &franchise.orders {
        let rows = order
            .entries
            .iter()
            .filter_map(|entry| {
                let Target::Item(Item::Movie(id) | Item::Show(id) | Item::Season(id)) = entry.item
                else {
                    return None;
                };
                let (first, last) = match entry.episodes {
                    Some((first, last)) => (i32::try_from(first).ok(), last),
                    None => (None, None),
                };
                Some((
                    i32::try_from(entry.position).ok()?,
                    *numbers.get(&id)?,
                    first,
                    last.and_then(|last| i32::try_from(last).ok()),
                ))
            })
            .collect();
        orders.push(Written {
            name: &order.name,
            // The first is the default, at 0.
            position: i32::try_from(order.position)? - 1,
            description: order.description.clone(),
            provider: order.provider,
            rows,
        });
    }
    // An order that its file no longer has goes. One whose file was not read
    // this time stays.
    let read = |provider: &str| {
        franchise.source.contains(if provider == pack::PACKS {
            "packs@"
        } else {
            "viewing-orders"
        })
    };
    // Anime collections are another task's.
    let replaces = |provider: &str| provider != "anilist" && read(provider);
    let written = write(pool, &franchise.key, &franchise.name, &orders, replaces).await?;
    Ok(written.1)
}

/// Replace the titles of an order, unless they are as stored.
async fn items_of(tx: &mut Transaction<'_, Postgres>, order: i32, rows: &[Row]) -> Result<bool> {
    let stored: Vec<Row> = sqlx::query_as(
        "SELECT position,item_id,first_episode,last_episode FROM viewing_order_items
         WHERE order_id=$1 ORDER BY position",
    )
    .bind(order)
    .fetch_all(&mut **tx)
    .await?;
    if stored == rows {
        return Ok(false);
    }
    sqlx::query("DELETE FROM viewing_order_items WHERE order_id=$1")
        .bind(order)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO viewing_order_items(order_id,position,item_id,first_episode,last_episode)
         SELECT $1,* FROM unnest($2::int[],$3::int[],$4::int[],$5::int[])",
    )
    .bind(order)
    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.3).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// What became of asking for a title.
#[derive(PartialEq)]
pub(crate) enum Asked {
    /// Queued now.
    Queued,
    /// Still in the queue.
    Waiting,
    /// Read, not found, failed lately, or not to be asked for.
    Settled,
}

/// Ask for a title like any other lookup, but behind everything that waits.
pub(crate) async fn ask(pool: &PgPool, title: &NotRead) -> Result<Asked> {
    let claims = title
        .ids
        .iter()
        .map(|(provider, id)| ((*provider).to_owned(), id.clone()))
        .collect();
    let Some(key) = lookup::primary(title.kind, &claims, LANGUAGE) else {
        return Ok(Asked::Settled);
    };
    queue(pool, &key).await
}

async fn queue(pool: &PgPool, key: &SourceKey) -> Result<Asked> {
    let mut tx = pool.begin().await?;
    if let Some(source) = sources::status(&mut tx, key).await?
        && !source.stale
    {
        return Ok(match source.state.as_str() {
            "waiting" | "running" => Asked::Waiting,
            _ => Asked::Settled,
        });
    }
    if !sources::enabled(&mut tx, &key.provider).await? {
        return Ok(Asked::Settled);
    }
    let (open, _) = crate::limits::open(&mut tx, uuid::Uuid::nil()).await?;
    if open >= crate::limits::ALL_QUEUE {
        return Ok(Asked::Settled);
    }
    sources::request(
        &mut tx,
        None,
        &key.provider,
        &key.kind,
        &key.external,
        &key.language,
    )
    .await?;
    tx.commit().await?;
    Ok(Asked::Queued)
}

/// Run again soon, unless the task is paused.
async fn look_again(pool: &PgPool, minutes: i32) -> Result<()> {
    sqlx::query(
        "UPDATE tasks SET next_run_at=least(next_run_at,now()+make_interval(mins=>$1))
         WHERE name='viewing_orders' AND isfinite(next_run_at)",
    )
    .bind(minutes)
    .execute(pool)
    .await?;
    Ok(())
}

/// The kept source of the given key, and whether its answer is `body`.
async fn same(pool: &PgPool, key: &str, body: &[u8]) -> Result<bool> {
    let kept: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT a.body FROM sources s JOIN answers a ON a.source_id=s.id
         WHERE s.provider='github' AND s.section=$1 AND s.key=$2",
    )
    .bind(SECTION)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(kept
        .map(|kept| sources::unpack(&kept))
        .transpose()?
        .as_deref()
        == Some(body))
}

/// Make the task due when our own files are not the ones last stored.
pub(crate) async fn wake(pool: &PgPool) -> Result<()> {
    if !same(pool, OWN_KEY, &source::own_checksum()).await? {
        look_again(pool, 0).await?;
    }
    Ok(())
}

async fn keep_own(pool: &PgPool) -> Result<()> {
    let checksum = source::own_checksum();
    if same(pool, OWN_KEY, &checksum).await? {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let id = sources::request(&mut tx, None, "github", SECTION, OWN_KEY, "und").await?;
    sources::answer(&mut tx, id, &checksum).await?;
    sources::finish(&mut tx, id, sources::Finish::Ready).await?;
    tx.commit().await?;
    Ok(())
}

/// Bring the stored orders up to the files and to what has been read. Returns
/// how many franchises changed. Nothing is deleted for a source that is gone.
///
/// Between the full runs only the franchises with waiting titles are done.
pub(crate) async fn sync(pool: &PgPool) -> Result<i64> {
    let (only, full) = {
        let waiting = WAITING.lock().expect("waiting titles");
        let full =
            waiting.franchises.is_empty() || waiting.full.is_none_or(|last| last.elapsed() >= FULL);
        (waiting.franchises.clone(), full)
    };
    let packs = packs(pool).await?;
    let franchises = source::merge(
        packs.map_or_else(Vec::new, |packs| packs.franchises()),
        source::own(),
    );
    let started = Instant::now();
    let mut changed = 0;
    let mut unread = 0;
    let (mut queued, mut pending) = (0, 0);
    let mut waiting = HashMap::new();
    let mut failed = None;
    for franchise in &franchises {
        if !full && !only.contains_key(&franchise.key) {
            continue;
        }
        let done = async {
            let resolved = resolve::resolve(pool, franchise).await?;
            let changed = store(pool, &resolved).await?;
            anyhow::Ok((resolved, changed))
        };
        let (resolved, wrote) = match done.await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(franchise = franchise.key, "viewing orders: {error:#}");
                failed = Some(error);
                continue;
            }
        };
        changed += i64::from(wrote);
        for refusal in &resolved.refused {
            let entry = (
                resolved.key.clone(),
                refusal.title.clone(),
                refusal.reason.clone(),
            );
            if LOGGED.lock().expect("logged titles").insert(entry) {
                tracing::warn!(
                    franchise = resolved.key,
                    title = refusal.title,
                    "viewing order title left out: {}",
                    refusal.reason
                );
            }
        }
        for (title, ours) in &resolved.vouched {
            let entry = (resolved.key.clone(), title.clone(), ours.clone());
            if LOGGED.lock().expect("logged titles").insert(entry) {
                tracing::info!(
                    franchise = resolved.key,
                    title,
                    ours,
                    "viewing order title taken on its IDs"
                );
            }
        }
        let titles: HashSet<_> = resolved
            .orders
            .iter()
            .flat_map(|order| &order.entries)
            .filter_map(|entry| match &entry.item {
                Target::NotRead(title) => Some((title.kind, title.ids.clone())),
                Target::Item(_) => None,
            })
            .collect();
        unread += titles.len();
        let mut any = false;
        for (kind, ids) in titles {
            let title = NotRead {
                kind,
                ids,
                season: None,
            };
            match ask(pool, &title).await.context("asking for a title")? {
                Asked::Queued => {
                    queued += 1;
                    any = true;
                }
                Asked::Waiting => {
                    pending += 1;
                    any = true;
                }
                Asked::Settled => {}
            }
        }
        let left = if any {
            GRACE
        } else {
            only.get(&franchise.key).map_or(0, |left| left - 1)
        };
        if left > 0 {
            waiting.insert(franchise.key.clone(), left);
        }
    }
    let soon = !waiting.is_empty();
    {
        let mut state = WAITING.lock().expect("waiting titles");
        state.franchises = waiting;
        if full {
            state.full = Some(started);
        }
    }
    if soon {
        look_again(pool, SOON_MINUTES).await?;
    }
    if failed.is_none() && full {
        keep_own(pool).await?;
    }
    tracing::info!(
        full,
        changed,
        unread,
        asked = queued,
        waiting = pending,
        "viewing orders"
    );
    match failed {
        Some(error) => Err(error),
        None => Ok(changed),
    }
}
