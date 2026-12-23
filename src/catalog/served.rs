//! What the service reads once records are no longer copied: they are composed
//! when asked for, and `projection` keeps only a small typed row for each record
//! and language, with its revision and a digest of the composed record.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
    time::Instant,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Tx,
    compose::{Composed, compose},
    model::{Link, Record},
};
use crate::archive::catalog::Row;

pub(crate) mod read;
mod rows;
pub(crate) use rows::store;

/// Whether the service reads and writes this way. Turned on once search and
/// browsing no longer read the ClickHouse documents.
pub(crate) const ON: bool = true;

static POOL: OnceLock<PgPool> = OnceLock::new();

/// Keep the pool for reads of MusicBrainz made from inside a transaction.
pub(crate) fn connect(pool: &PgPool) {
    let _ = POOL.set(pool.clone());
}

pub(crate) fn pool() -> Result<&'static PgPool> {
    POOL.get().context("the database is not connected")
}

fn relation_date(links: &[Link]) -> String {
    links
        .iter()
        .filter(|l| matches!(l.relation.as_str(), "store_release" | "release_group"))
        .filter_map(|l| l.date.clone())
        .max()
        .unwrap_or_default()
}

/// The document of an edition, as the ClickHouse storage kept it.
fn row(item: &Composed, revision: i64, names: Vec<String>) -> Result<Row> {
    Ok(Row {
        entity_id: item.record.id,
        language: item.record.language.clone(),
        revision,
        body: serde_json::to_string(&serde_json::to_value(&item.record)?)?,
        links: serde_json::to_string(&serde_json::to_value(&item.links)?)?,
        localized: serde_json::to_string(&item.localized)?,
        names,
    })
}

fn names(item: &Composed) -> Result<Vec<String>> {
    let names = super::search_names(&item.record.title, &item.record.aliases);
    row(item, 0, Vec::new())?.with_translations(names)
}

fn kind(record: &Record) -> Result<String> {
    serde_json::to_value(&record.detail)?["kind"]
        .as_str()
        .map(str::to_owned)
        .context("missing catalog kind")
}

/// The revision and names of the visible editions, by record and language.
async fn saved(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<BTreeMap<(Uuid, String), (i64, Vec<String>)>> {
    let rows: Vec<(Uuid, String, i64, Vec<String>)> = sqlx::query_as(
        "SELECT entity_id,language,revision,names FROM projection
         WHERE entity_id=ANY($1) AND visible",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, language, revision, names)| ((id, language), (revision, names)))
        .collect())
}

/// Every edition that these records have a row for.
pub(crate) async fn documents(ids: &[Uuid]) -> Result<Vec<Row>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let pool = pool()?;
    let started = Instant::now();
    let mut conn = pool.acquire().await?;
    let mut saved = saved(&mut conn, ids).await?;
    let known: Vec<Uuid> = saved.keys().map(|k| k.0).collect();
    let mut rows = Vec::with_capacity(saved.len());
    for item in compose(pool, &mut conn, &known, None).await? {
        let key = (item.record.id, item.record.language.clone());
        if let Some((revision, names)) = saved.remove(&key) {
            rows.push(row(&item, revision, names)?);
        }
    }
    tracing::info!(
        asked = ids.len(),
        built = rows.len(),
        ms = started.elapsed().as_millis() as u64,
        "composed records"
    );
    Ok(rows)
}

/// Only the links to `targets` and the title of each owner.
pub(crate) async fn linked_scope(
    pool: &PgPool,
    owners: &[Uuid],
    targets: &[Uuid],
) -> Result<Tx<'static>> {
    let wanted: std::collections::BTreeSet<String> = targets.iter().map(Uuid::to_string).collect();
    let mut rows = documents(owners).await?;
    for row in &mut rows {
        let body: Value = serde_json::from_str(&row.body)?;
        let mut links: Vec<Value> = serde_json::from_str(&row.links)?;
        links.retain(|l| {
            l["entity_id"]
                .as_str()
                .is_some_and(|id| wanted.contains(id))
        });
        row.body = json!({"title": body["title"]}).to_string();
        row.links = serde_json::to_string(&links)?;
        row.localized = "{}".into();
        row.names.clear();
    }
    Ok(crate::archive::catalog::scoped(pool, rows).await?)
}

/// The links of one edition as this transaction would build it.
pub(crate) async fn links(
    conn: &mut PgConnection,
    id: Uuid,
    language: &str,
) -> Result<Option<Vec<Link>>> {
    // Composing a season composes what it is made from, never its series, so
    // this does not come back here.
    let built = Box::pin(compose(pool()?, conn, &[id], Some(language))).await?;
    Ok(built.into_iter().next().map(|c| c.links))
}

/// Write the row of an edition. Returns the new revision, when the record
/// changed or was hidden.
pub(crate) async fn publish(
    tx: &mut Tx<'_>,
    record: &Record,
    links: &[Link],
) -> Result<Option<i64>> {
    // The variants of other languages come from the sources of this record.
    let (_, mut observed) = super::compose::observed(pool()?, tx, &[record.id]).await?;
    let sources = observed.remove(&record.id).unwrap_or_default();
    let item = Composed {
        localized: super::compose::variants(&sources, &record.language)?,
        record: record.clone(),
        links: links.to_vec(),
    };
    Ok(store(tx, std::slice::from_ref(&item), false)
        .await?
        .pop()
        .map(|c| c.2))
}

/// Withdraw the `und` edition that a record had before its first source in a
/// language. Nothing builds it again, and a request for a language without an
/// edition would be given it. The caller has another edition to serve.
pub(crate) async fn retire_und(tx: &mut Tx<'_>, id: Uuid) -> Result<bool> {
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE projection SET revision=revision+1
         WHERE entity_id=$1 AND language='und' AND visible RETURNING revision",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(revision) = revision else {
        return Ok(false);
    };
    super::store::change(tx, id, "und", revision, "delete", None).await?;
    Ok(true)
}

pub(crate) async fn withdraw(conn: &mut PgConnection, id: Uuid, language: &str) -> Result<()> {
    sqlx::query("UPDATE projection SET visible=false WHERE entity_id=$1 AND language=$2")
        .bind(id)
        .bind(language)
        .execute(&mut *conn)
        .await?;
    rows::choose_main(conn, &[id]).await?;
    Ok(())
}

/// Fill the typed columns and the digest of every row from the composed
/// records. Revisions stay, so that clients do not see every record as changed.
pub(crate) async fn backfill(pool: &PgPool) -> Result<u64> {
    anyhow::ensure!(
        ON,
        "the ClickHouse documents are still being written: switch first"
    );
    // Records of MusicBrainz are read from `mb`. Drop the copies made before.
    let copies = sqlx::query(
        "UPDATE source_record SET document=NULL,facts=NULL,archive_id=NULL,archive_sha=NULL
         WHERE provider='musicbrainz' AND document IS NOT NULL AND kind NOT LIKE 'search%'",
    )
    .execute(pool)
    .await?
    .rows_affected();
    println!("{copies} copies of MusicBrainz records emptied");
    let mut conn = pool.acquire().await?;
    while rows::credit(&mut conn).await? > 0 {}
    drop(conn);
    // Four parts of the ID range at once, each in short transactions.
    let part = u128::MAX / 4;
    let (a, b, c, d) = tokio::try_join!(
        fill(pool, 0, part),
        fill(pool, part, part * 2),
        fill(pool, part * 2, part * 3),
        fill(pool, part * 3, u128::MAX),
    )?;
    let sum = |n: usize| a[n] + b[n] + c[n] + d[n];
    println!(
        "{} und editions from before a localized source are withdrawn",
        sum(2)
    );
    println!("{} rows have no composed record and are unchanged", sum(1));
    Ok(sum(0))
}

/// Records after one ID, up to and including another. Returns how many rows
/// were filled, have no composed record, and were withdrawn.
async fn fill(pool: &PgPool, from: u128, to: u128) -> Result<[u64; 3]> {
    let mut after = Uuid::from_u128(from);
    let end = Uuid::from_u128(to);
    let mut pages = 0u32;
    let (mut filled, mut missing, mut retired) = (0u64, 0u64, 0u64);
    loop {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT entity_id FROM projection WHERE entity_id>$1 AND entity_id<=$2
             ORDER BY entity_id LIMIT 64",
        )
        .bind(after)
        .bind(end)
        .fetch_all(pool)
        .await?;
        let Some(&last) = ids.last() else {
            return Ok([filled, missing, retired]);
        };
        after = last;
        pages += 1;
        if pages % 50 == 0 {
            let done = (after.as_u128() - from) / ((to - from) / 100);
            println!("part {} · {done}%", from / (u128::MAX / 4) + 1);
        }
        let mut tx = pool.begin().await?;
        let mut rows = saved(&mut tx, &ids).await?;
        let items: Vec<Composed> = compose(pool, &mut tx, &ids, None)
            .await?
            .into_iter()
            .filter(|item| {
                rows.remove(&(item.record.id, item.record.language.clone()))
                    .is_some()
            })
            .collect();
        filled += store(&mut tx, &items, true).await?.len() as u64;
        let localized: BTreeSet<Uuid> = items
            .iter()
            .filter(|item| item.record.language != "und")
            .map(|item| item.record.id)
            .collect();
        missing += rows.len() as u64;
        for id in localized {
            if rows.contains_key(&(id, "und".to_owned())) && retire_und(&mut tx, id).await? {
                retired += 1;
                missing -= 1;
            }
        }
        tx.commit().await?;
    }
}
