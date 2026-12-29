//! What a proxy in front of us holds. A finished answer stays at Cloudflare for
//! long and is flushed when one of the records in it changes. So each answer is
//! noted here with every ID in it before it is given out. Without a flush that
//! works, answers hold only for a short time.
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Longer addresses and larger answers are held for a short time only.
const ADDRESS: usize = 500;
const IDS: usize = 3_000;
/// The oldest answers beyond this many are flushed.
const ANSWERS: i64 = 500_000;
/// Changes that are looked for in one step.
const CHANGES: i64 = 5_000;
/// What one request to Cloudflare may name.
const BATCH: i64 = 100;
/// Cloudflare takes five requests a minute that name tags, from all zones of an
/// account together. Those that name addresses have far more room.
const TAG_PAUSE: Duration = Duration::from_secs(30);

struct Settings {
    purge: String,
    token: String,
}

static SETTINGS: LazyLock<Option<Settings>> = LazyLock::new(|| {
    let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let zone = set("HEYA_METADATA_CLOUDFLARE_ZONE")?;
    let token = set("HEYA_METADATA_CLOUDFLARE_PURGE_TOKEN")?;
    let api = set("HEYA_METADATA_CLOUDFLARE_API")
        .unwrap_or_else(|| "https://api.cloudflare.com/client/v4".into());
    Some(Settings {
        purge: format!("{api}/zones/{zone}/purge_cache"),
        token,
    })
});

/// The pool that notes the answers.
static POOL: OnceLock<PgPool> = OnceLock::new();

pub(crate) fn enabled() -> bool {
    SETTINGS.is_some()
}

pub(crate) fn note_in(pool: &PgPool) {
    if enabled() {
        let _ = POOL.set(pool.clone());
    }
}

/// The tag under which an answer in several languages is flushed.
pub(crate) fn tag(address: &str) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(address);
    hex::encode(&digest[..12])
}

/// Every ID in a text.
fn ids(body: &[u8]) -> HashSet<Uuid> {
    let mut found = HashSet::new();
    let mut at = 0;
    while let Some(window) = body.get(at..at + 36) {
        if [8, 13, 18, 23].iter().all(|&dash| window[dash] == b'-')
            && let Ok(id) = Uuid::try_parse_ascii(window)
        {
            found.insert(id);
            at += 36;
        } else {
            at += 1;
        }
    }
    found
}

/// Note a finished answer, so that a change of a record in it flushes it.
/// False when it must not be held for long.
pub(crate) async fn note(address: &str, body: &[u8], by_tag: bool) -> bool {
    let Some(pool) = POOL.get().filter(|_| address.len() <= ADDRESS) else {
        return false;
    };
    let ids: Vec<Uuid> = ids(body).into_iter().collect();
    if ids.is_empty() || ids.len() > IDS {
        return false;
    }
    let noting = async {
        if !works(pool).await? {
            return Ok(false);
        }
        // Each language has its own answer under one tag.
        sqlx::query(
            "INSERT INTO edge_answers(address,by_tag,item_uuids) VALUES ($1,$2,$3)
             ON CONFLICT (address) DO UPDATE SET given_at=now(),
                 item_uuids=CASE WHEN excluded.by_tag
                     THEN ARRAY(SELECT unnest(edge_answers.item_uuids)
                                UNION SELECT unnest(excluded.item_uuids))
                     ELSE excluded.item_uuids END",
        )
        .bind(address)
        .bind(by_tag)
        .bind(&ids)
        .execute(pool)
        .await?;
        Ok::<bool, sqlx::Error>(true)
    };
    match tokio::time::timeout(Duration::from_secs(1), noting).await {
        Ok(Ok(noted)) => noted,
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not note an answer for the edge");
            false
        }
        Err(_) => false,
    }
}

/// Whether the flush was at work lately and nothing waits for it for long.
async fn works(pool: &PgPool) -> sqlx::Result<bool> {
    static KNOWN: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    if let Some((at, works)) = *KNOWN.lock().unwrap_or_else(|e| e.into_inner())
        && at.elapsed() < Duration::from_secs(5)
    {
        return Ok(works);
    }
    let works: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM edge_state WHERE worked_at>now()-interval '2 minutes'
                AND (all_at IS NULL OR all_at>now()-interval '10 minutes'))
            AND NOT EXISTS(SELECT FROM edge_answers WHERE flush_at<now()-interval '10 minutes')",
    )
    .fetch_one(pool)
    .await?;
    *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), works));
    Ok(works)
}

/// Items that changed without a row in `changes`, in the transaction that
/// changes them.
pub(crate) async fn changed(conn: &mut PgConnection, items: &[i32]) -> sqlx::Result<()> {
    if enabled() && !items.is_empty() {
        sqlx::query("INSERT INTO edge_changes(item_uuid) SELECT uuid FROM items WHERE id=ANY($1)")
            .bind(items)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Look for the answers of changed items and flush them, until the process
/// stops. Only the one worker of a database runs this.
pub(crate) async fn work(pool: PgPool, stop: CancellationToken) -> Result<()> {
    let Some(settings) = SETTINGS.as_ref() else {
        stop.cancelled().await;
        return Ok(());
    };
    let client = crate::loopback::guard(reqwest::Client::builder())
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut tags_at: Option<Instant> = None;
    let mut trimmed: Option<Instant> = None;
    let mut failures = 0u32;
    loop {
        if trimmed.is_none_or(|at| at.elapsed() > Duration::from_secs(600)) {
            trimmed = Some(Instant::now());
            if let Err(error) = trim(&pool).await {
                tracing::warn!("could not count the answers at the edge: {error:#}");
            }
        }
        let tags = tags_at.is_none_or(|at| at.elapsed() >= TAG_PAUSE);
        let done = async {
            look(&pool).await?;
            if tags && flush_all(&pool, &client, settings).await? {
                tags_at = Some(Instant::now());
                return Ok(0);
            }
            let flushed = flush(&pool, &client, settings, false).await?;
            if tags && flush(&pool, &client, settings, true).await? > 0 {
                tags_at = Some(Instant::now());
            }
            anyhow::Ok(flushed)
        }
        .await;
        let pause = match done {
            // A full batch: more waits.
            Ok(flushed) if flushed == BATCH as usize => Duration::from_millis(500),
            Ok(_) => {
                failures = 0;
                Duration::from_secs(3)
            }
            Err(error) => {
                failures += 1;
                tracing::warn!(failures, "could not flush the edge: {error:#}");
                Duration::from_secs(15 << failures.min(5))
            }
        };
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(pause) => {}
        }
    }
}

/// Mark the answers that hold a changed item, or that a new item belongs into.
async fn look(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    // A new version of the program can give another answer, also where no
    // record is in it, such as the start page.
    sqlx::query(
        "INSERT INTO edge_state(last_change,version,all_at) SELECT last_change,$1,now() FROM service
         ON CONFLICT DO NOTHING",
    )
    .bind(crate::VERSION)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE edge_state SET version=$1,all_at=now() WHERE version<>$1")
        .bind(crate::VERSION)
        .execute(&mut *tx)
        .await?;
    // `changes` has its numbers in the order of the commits.
    sqlx::query(
        "WITH new AS (
             SELECT c.id,c.item_uuid,c.merged_into FROM changes c, edge_state s
             WHERE c.id>s.last_change ORDER BY c.id LIMIT 20000
         ), kept AS (
             INSERT INTO edge_changes(item_uuid)
             SELECT item_uuid FROM new UNION SELECT merged_into FROM new
             WHERE merged_into IS NOT NULL
         )
         UPDATE edge_state SET last_change=n.id FROM (SELECT max(id) AS id FROM new) n
         WHERE n.id IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    loop {
        let mut tx = pool.begin().await?;
        let due: Vec<(i64, Uuid, bool)> = sqlx::query_as(
            "(SELECT id,item_uuid,false FROM edge_changes WHERE passed_at IS NULL LIMIT $1)
             UNION ALL
             (SELECT id,item_uuid,true FROM edge_changes
              WHERE passed_at<now()-interval '2 minutes' LIMIT $1)",
        )
        .bind(CHANGES)
        .fetch_all(&mut *tx)
        .await?;
        for again in [false, true] {
            let of = |(_, uuid, second): &(i64, Uuid, bool)| (*second == again).then_some(*uuid);
            let uuids: Vec<Uuid> = due.iter().filter_map(of).collect();
            if uuids.is_empty() {
                continue;
            }
            // A new release belongs into the lists of its artists, labels and
            // album, and into those of the songs on it. The second time only
            // what was given out since shortly before the first can be old.
            sqlx::query(
                "WITH c AS MATERIALIZED (SELECT id FROM items WHERE uuid=ANY($1)),
                 releases_of AS (SELECT r.item_id,r.album_id,r.artist_credit_id
                     FROM releases r JOIN c ON c.id=r.item_id),
                 near AS (
                     SELECT album_id AS id FROM releases_of
                     UNION SELECT l.label_id FROM release_labels l JOIN c ON c.id=l.release_id
                     UNION SELECT t.song_id FROM tracks t JOIN c ON c.id=t.release_id
                     UNION SELECT n.artist_id FROM artist_credit_names n WHERE n.artist_credit_id IN (
                         SELECT artist_credit_id FROM releases_of
                         UNION SELECT a.artist_credit_id FROM albums a JOIN c ON c.id=a.item_id
                         UNION SELECT s.artist_credit_id FROM songs s JOIN c ON c.id=s.item_id)
                     UNION SELECT s.show_id FROM seasons s JOIN c ON c.id=s.item_id
                     UNION SELECT e.season_id FROM episodes e JOIN c ON c.id=e.item_id
                     UNION SELECT s.show_id FROM episodes e JOIN c ON c.id=e.item_id
                         JOIN seasons s ON s.item_id=e.season_id
                     UNION SELECT p.person_id FROM credits p JOIN c ON c.id=p.item_id
                 )
                 UPDATE edge_answers SET flush_at=now()
                 WHERE flush_at IS NULL AND (NOT $2 OR given_at>now()-interval '10 minutes')
                   AND item_uuids && (SELECT coalesce(array_agg(uuid),'{}') FROM (
                       SELECT unnest($1::uuid[]) AS uuid
                       UNION SELECT i.uuid FROM near JOIN items i ON i.id=near.id) all_of)",
            )
            .bind(&uuids)
            .bind(again)
            .execute(&mut *tx)
            .await?;
        }
        let rows: Vec<i64> = due.iter().map(|(id, ..)| *id).collect();
        sqlx::query("DELETE FROM edge_changes WHERE id=ANY($1) AND passed_at IS NOT NULL")
            .bind(&rows)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE edge_changes SET passed_at=clock_timestamp() WHERE id=ANY($1)")
            .bind(&rows)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if (rows.len() as i64) < CHANGES {
            break;
        }
    }
    sqlx::query("UPDATE edge_state SET worked_at=now()")
        .execute(pool)
        .await?;
    Ok(())
}

/// Ask Cloudflare to forget the answers that wait longest. Gives how many.
async fn flush(
    pool: &PgPool,
    client: &reqwest::Client,
    settings: &Settings,
    by_tag: bool,
) -> Result<usize> {
    let waiting: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,address FROM edge_answers WHERE flush_at IS NOT NULL AND by_tag=$1
         ORDER BY flush_at,id LIMIT $2",
    )
    .bind(by_tag)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    if waiting.is_empty() {
        return Ok(0);
    }
    let names: Vec<String> = waiting
        .iter()
        .map(|(_, address)| {
            if by_tag {
                tag(address)
            } else {
                address.clone()
            }
        })
        .collect();
    let body = if by_tag {
        json!({ "tags": names })
    } else {
        json!({ "files": names })
    };
    ask(client, settings, &body).await?;
    let ids: Vec<i64> = waiting.iter().map(|(id, _)| *id).collect();
    let mut tx = pool.begin().await?;
    // An answer that was given out just now can reach the edge after the flush.
    // Its row stays, for the second look and for the next change.
    sqlx::query(
        "DELETE FROM edge_answers WHERE id=ANY($1) AND given_at<now()-interval '2 minutes'",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE edge_answers SET flush_at=NULL WHERE id=ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE edge_state SET flushed_at=now()")
        .execute(&mut *tx)
        .await?;
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM edge_answers WHERE flush_at IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    tracing::info!(answers = ids.len(), by_tag, left, "Flushed the edge");
    Ok(ids.len())
}

/// Flush the whole zone when a new version asks for it. Such a request shares
/// the allowance of the tags.
async fn flush_all(pool: &PgPool, client: &reqwest::Client, settings: &Settings) -> Result<bool> {
    let due: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM edge_state WHERE all_at IS NOT NULL)")
            .fetch_one(pool)
            .await?;
    if !due {
        return Ok(false);
    }
    ask(client, settings, &json!({ "purge_everything": true })).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM edge_answers WHERE given_at<now()-interval '2 minutes'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE edge_state SET all_at=NULL,flushed_at=now()")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(
        version = crate::VERSION,
        "Flushed the whole edge for this version"
    );
    Ok(true)
}

/// One request to Cloudflare. Its token is in no error.
async fn ask(client: &reqwest::Client, settings: &Settings, body: &Value) -> Result<()> {
    let answer = client
        .post(&settings.purge)
        .bearer_auth(&settings.token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Cloudflare did not answer")?;
    let status = answer.status();
    let text = crate::response_body::read(answer, 64 * 1024)
        .await
        .ok()
        .context("Cloudflare's answer broke off")?;
    let said: Value = serde_json::from_slice(&text).unwrap_or_default();
    ensure!(
        status.is_success() && said["success"] == true,
        "Cloudflare refused with {status}: {}",
        said["errors"][0]["message"].as_str().unwrap_or("no reason")
    );
    Ok(())
}

async fn trim(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE edge_answers SET flush_at=now() WHERE flush_at IS NULL AND id IN (
             SELECT id FROM edge_answers ORDER BY given_at
             LIMIT greatest((SELECT count(*) FROM edge_answers)-$1,0))",
    )
    .bind(ANSWERS)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_id_in_an_answer_is_found_once() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let body = format!(
            r#"{{"id":"{a}","list":[{{"id":"{b}"}},{{"id":"{a}"}}],"not":"0000-1"}}<a href="/catalog/{b}">"#
        );
        assert_eq!(ids(body.as_bytes()), HashSet::from([a, b]));
        assert!(ids(b"short").is_empty());
    }
}
