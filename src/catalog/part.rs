//! Part a store release from the MusicBrainz release that it was joined with.
//! The store's record comes back under its former ID, is filled from the kept
//! answer, so no shop is asked, and is noted as another thing than the one it
//! left. What stood before is written to a file that puts it back.

use std::{io::Write, path::Path};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use uuid::Uuid;

/// Where a shop's answer about a release puts rows under its own name.
const SHOP_ROWS: [&str; 14] = [
    "artwork",
    "country_releases",
    "credits",
    "descriptions",
    "external_ids",
    "item_companies",
    "item_genres",
    "lyrics",
    "ratings",
    "relations",
    "titles",
    "videos",
    "watch_offers",
    "websites",
];

/// One line of a list: the ID that the store release had, the ID of the release
/// that holds it now, and the shop that it came from.
struct Line {
    was: Uuid,
    now: Uuid,
    shop: String,
}

fn lines(path: &Path) -> Result<Vec<Line>> {
    std::fs::read_to_string(path)
        .with_context(|| format!("read {}", path.display()))?
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut words = line.split_whitespace();
            let mut word = || words.next().with_context(|| format!("short line: {line}"));
            Ok(Line {
                was: word()?.parse()?,
                now: word()?.parse()?,
                shop: word()?.to_owned(),
            })
        })
        .collect()
}

/// The parts of a line that must hold before anything is written.
struct Found {
    record: i32,
    source: i32,
    title: String,
}

async fn found(tx: &mut Transaction<'_, Postgres>, line: &Line) -> Result<Found> {
    let merged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM item_merges WHERE old_uuid=$1 AND new_uuid=$2)
           AND NOT EXISTS (SELECT FROM items WHERE uuid=$1)",
    )
    .bind(line.was)
    .bind(line.now)
    .fetch_one(&mut **tx)
    .await?;
    ensure!(merged, "{} was not joined with {}", line.was, line.now);
    let record: i32 = sqlx::query_scalar(
        "SELECT i.id FROM items i JOIN musicbrainz_records m ON m.item_id=i.id
         WHERE i.uuid=$1 AND i.kind='release' FOR UPDATE OF i",
    )
    .bind(line.now)
    .fetch_optional(&mut **tx)
    .await?
    .with_context(|| format!("{} is not a MusicBrainz release", line.now))?;
    // Two records of one shop on a release cannot be told apart here.
    let sources: Vec<(i32, String)> = sqlx::query_as(
        "SELECT s.id,coalesce(t.title,i.title) FROM sources s
         JOIN answers a ON a.source_id=s.id JOIN items i ON i.id=s.item_id
         LEFT JOIN titles t ON t.item_id=s.item_id AND t.provider=s.provider AND t.type='main'
         WHERE s.item_id=$1 AND s.provider=$2 AND s.section='release'
         ORDER BY s.id",
    )
    .bind(record)
    .bind(&line.shop)
    .fetch_all(&mut **tx)
    .await?;
    ensure!(
        sources.iter().all(|s| s.0 == sources[0].0) && !sources.is_empty(),
        "{} holds {} kept answers of {}, not one",
        line.now,
        sources.len(),
        line.shop
    );
    let (source, title) = sources[0].clone();
    Ok(Found {
        record,
        source,
        title,
    })
}

/// Without `before` nothing is written. With it, what stood is saved there, one
/// line for each parting, in the form that [`put_back`] reads.
pub(crate) async fn part(pool: &PgPool, list: &Path, before: Option<&Path>) -> Result<()> {
    let lines = lines(list)?;
    let mut tx = pool.begin().await?;
    let mut failed = 0;
    for line in &lines {
        match found(&mut tx, line).await {
            Ok(found) => println!("{} leaves {}: {}", line.was, line.now, found.title),
            Err(error) => {
                failed += 1;
                println!("{error:#}");
            }
        }
    }
    tx.rollback().await?;
    ensure!(failed == 0, "{failed} lines fail; nothing was written");
    let Some(before) = before else {
        println!("{} releases would part; nothing was written", lines.len());
        return Ok(());
    };
    let mut file = std::fs::File::create_new(before)
        .with_context(|| format!("create {}", before.display()))?;
    for line in &lines {
        let mut tx = pool.begin().await?;
        let found = found(&mut tx, line).await?;
        let mut rows = serde_json::Map::new();
        for table in SHOP_ROWS {
            let taken: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
                "DELETE FROM {table} t WHERE item_id=$1 AND provider=$2 RETURNING to_jsonb(t)"
            )))
            .bind(found.record)
            .bind(&line.shop)
            .fetch_all(&mut *tx)
            .await?;
            rows.insert(table.to_owned(), taken.into());
        }
        let stood = json!({
            "was": line.was,
            "now": line.now,
            "source": found.source,
            "rows": rows,
        });
        writeln!(file, "{stood}")?;
        // What stood is on disk before the change is kept.
        file.sync_all()?;
        let item: i32 = sqlx::query_scalar(
            "INSERT INTO items(kind,title,uuid) VALUES('release',$1,$2) RETURNING id",
        )
        .bind(&found.title)
        .bind(line.was)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO releases(item_id) VALUES($1)")
            .bind(item)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE sources SET item_id=$2 WHERE id=$1")
            .bind(found.source)
            .bind(item)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO match_decisions(item_id,other_id,action,reason)
             VALUES($1,$2,'separate','the songs are of another release')",
        )
        .bind(item)
        .bind(found.record)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM item_merges WHERE old_uuid=$1")
            .bind(line.was)
            .execute(&mut *tx)
            .await?;
        crate::catalog::save::choose(&mut tx, &[found.record]).await?;
        crate::items::changed_many(&mut tx, &[found.record, item]).await?;
        tx.commit().await?;
        ensure!(
            crate::movies::reapply(pool, found.source).await?,
            "{} parted, but its kept answer cannot be read",
            line.was
        );
        println!("{} parted from {}", line.was, line.now);
    }
    Ok(())
}

/// Join again what the lines of a before-file parted.
pub(crate) async fn put_back(pool: &PgPool, before: &Path) -> Result<()> {
    for stood in std::fs::read_to_string(before)?.lines() {
        let stood: Value = serde_json::from_str(stood)?;
        let id =
            |name: &str| -> Result<Uuid> { Ok(stood[name].as_str().context("no ID")?.parse()?) };
        let (was, now) = (id("was")?, id("now")?);
        let source = i32::try_from(stood["source"].as_i64().context("no source")?)?;
        let mut tx = pool.begin().await?;
        let record: i32 = sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1 FOR UPDATE")
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let parted: Option<i32> = sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1")
            .bind(was)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(parted) = parted else {
            println!("{was}: not parted");
            continue;
        };
        sqlx::query("UPDATE sources SET item_id=$2 WHERE id=$1")
            .bind(source)
            .bind(record)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM items WHERE id=$1")
            .bind(parted)
            .execute(&mut *tx)
            .await?;
        for table in SHOP_ROWS {
            // Only `external_ids`, `item_companies`, `item_genres`, `videos`,
            // `relations`, `websites`, `lyrics` and `watch_offers` have no
            // identity of their own; the clause does nothing for them.
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {table} OVERRIDING SYSTEM VALUE
                 SELECT * FROM jsonb_populate_recordset(NULL::{table},$1)
                 ON CONFLICT DO NOTHING"
            )))
            .bind(&stood["rows"][table])
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO item_merges(old_uuid,new_uuid) VALUES($1,$2)")
            .bind(was)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO pending_change(item_uuid,action,merged_into) VALUES($1,'merged',$2)",
        )
        .bind(was)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        crate::catalog::save::choose(&mut tx, &[record]).await?;
        crate::items::changed_many(&mut tx, &[record]).await?;
        tx.commit().await?;
        println!("{was} joined with {now} again");
    }
    Ok(())
}
