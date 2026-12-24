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
    collections::{BTreeSet, HashSet},
    sync::{LazyLock, Mutex},
};

/// Where the packs are kept, among the other answers of providers.
const SECTION: &str = "viewing_orders";
const KEY: &str = "packs";
/// How soon to look again while asked titles are waiting.
const SOON_MINUTES: i32 = 3;
const LANGUAGE: &str = "en-US";

/// Titles that have been logged as left out.
static REFUSED: LazyLock<Mutex<HashSet<(String, String, String)>>> =
    LazyLock::new(Default::default);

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

/// Write what differs for one franchise. Returns whether anything did.
async fn store(pool: &PgPool, franchise: &Resolved) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let ids = [("heya", franchise.key.as_str())];
    let collection = items::find_or_create(&mut tx, "collection", &franchise.name, &ids).await?;
    let mut changed = sqlx::query("UPDATE items SET title=$2 WHERE id=$1 AND title<>$2")
        .bind(collection)
        .bind(&franchise.name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    let uuids: Vec<_> = franchise
        .orders
        .iter()
        .flat_map(|order| &order.entries)
        .filter_map(|entry| match entry.item {
            Target::Item(Item::Movie(id) | Item::Show(id) | Item::Season(id)) => Some(id),
            Target::NotRead(_) => None,
        })
        .collect();
    let numbers = items::by_uuid(&mut tx, &uuids).await?;

    let stored: Vec<(i32, String, i32, Option<String>, String)> = sqlx::query_as(
        "SELECT id,name,position,description,provider FROM viewing_orders
         WHERE collection_id=$1 FOR UPDATE",
    )
    .bind(collection)
    .fetch_all(&mut *tx)
    .await?;
    for order in &franchise.orders {
        // The first is the default, at 0.
        let position = i32::try_from(order.position)? - 1;
        let rows: Vec<Row> = order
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
        let known = stored.iter().find(|row| row.1 == order.name);
        let id = match known {
            Some((id, _, at, description, provider)) => {
                if (*at, description, provider.as_str())
                    != (position, &order.description, order.provider)
                {
                    sqlx::query(
                        "UPDATE viewing_orders SET position=$2,description=$3,provider=$4
                         WHERE id=$1",
                    )
                    .bind(id)
                    .bind(position)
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
                .bind(position)
                .bind(&order.name)
                .bind(&order.description)
                .bind(order.provider)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        changed |= items_of(&mut tx, id, &rows).await?;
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
    let gone: Vec<i32> = stored
        .iter()
        .filter(|row| read(&row.4) && franchise.orders.iter().all(|o| o.name != row.1))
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
    Ok(changed)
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
enum Asked {
    /// Queued now.
    Queued,
    /// Still in the queue.
    Waiting,
    /// Read, not found, failed lately, or not to be asked for.
    Settled,
}

/// Ask for a title like any other lookup, but behind everything that waits.
async fn ask(pool: &PgPool, title: &NotRead) -> Result<Asked> {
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
async fn look_again(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE tasks SET next_run_at=least(next_run_at,now()+make_interval(mins=>$1))
         WHERE name='viewing_orders' AND isfinite(next_run_at)",
    )
    .bind(SOON_MINUTES)
    .execute(pool)
    .await?;
    Ok(())
}

/// Bring the stored orders up to the files and to what has been read. Returns
/// how many franchises changed. Nothing is deleted for a source that is gone.
pub(crate) async fn sync(pool: &PgPool) -> Result<i64> {
    let packs = packs(pool).await?;
    let franchises = source::merge(
        packs.map_or_else(Vec::new, |packs| packs.franchises()),
        source::own(),
    );
    let mut changed = 0;
    let mut unread = BTreeSet::new();
    let mut failed = None;
    for franchise in &franchises {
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
            if REFUSED.lock().expect("refused titles").insert(entry) {
                tracing::warn!(
                    franchise = resolved.key,
                    title = refusal.title,
                    "viewing order title left out: {}",
                    refusal.reason
                );
            }
        }
        for entry in resolved.orders.iter().flat_map(|order| &order.entries) {
            if let Target::NotRead(title) = &entry.item {
                unread.insert((title.kind, title.ids.clone()));
            }
        }
    }
    let (mut queued, mut waiting) = (0, 0);
    for (kind, ids) in &unread {
        let title = NotRead {
            kind,
            ids: ids.clone(),
            season: None,
        };
        match ask(pool, &title).await.context("asking for a title")? {
            Asked::Queued => queued += 1,
            Asked::Waiting => waiting += 1,
            Asked::Settled => {}
        }
    }
    if queued + waiting > 0 {
        look_again(pool).await?;
    }
    tracing::info!(
        franchises = franchises.len(),
        changed,
        unread = unread.len(),
        asked = queued,
        waiting,
        "viewing orders"
    );
    match failed {
        Some(error) => Err(error),
        None => Ok(changed),
    }
}
