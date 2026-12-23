//! Optional local evidence for the existing provider pipeline. A miss or
//! unsupported source key falls back to the normal, rate-limited request.
use super::pg::{Mirror, Relation};
use crate::{
    catalog::{
        model::{Claims, Facts},
        music,
    },
    movies::SourceKey,
};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::{Connection, PgPool};
use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
    time::Duration,
};
use uuid::Uuid;

/// One published snapshot for the profile and all its credited groups. Use
/// the same upper bound as the paged provider adapter for prolific artists.
pub(crate) async fn facts(pool: &PgPool, key: &SourceKey) -> Result<Option<Facts>> {
    let Some(id) = Uuid::parse_str(&key.external)
        .ok()
        .filter(|_| key.kind == "artist")
    else {
        return Ok(local(pool, key)
            .await?
            .and_then(|doc| music::normalize(key, &doc)));
    };
    let Some(mirror) = Mirror::published(pool).await?.filter(|m| m.has("artist")) else {
        return Ok(None);
    };
    let listed = mirror.has("release-group") && id != music::VARIOUS_ARTISTS;
    // Neither read needs the other.
    let (doc, groups) = tokio::try_join!(mirror.get("artist", id), async {
        match listed {
            true => mirror
                .list(id, Relation::Groups, Some(music::MAX_GROUPS as i64), 0)
                .await
                .map(Some),
            false => Ok(None),
        }
    })?;
    let Some(mut doc) = doc else {
        return Ok(None);
    };
    let mut total = 0;
    if let Some(rows) = groups {
        total = rows.first().map_or(0, |row| row.0 as u64);
        doc["release-groups"] = Value::Array(rows.into_iter().map(|(_, value)| value).collect());
    }
    let Some(mut facts) = music::normalize(key, &doc) else {
        return Ok(None);
    };
    if total > 0 {
        facts
            .metrics
            .insert("musicbrainz.release_groups.total".into(), total);
        facts.metrics.insert(
            "musicbrainz.release_groups.through".into(),
            total.min(music::MAX_GROUPS),
        );
    }
    Ok(Some(facts))
}

async fn local(pool: &PgPool, key: &SourceKey) -> Result<Option<Value>> {
    let Some((kind, _)) = music::endpoint(&key.kind) else {
        return Ok(None);
    };
    let page = music::group_address(key);
    let Ok(id) = Uuid::parse_str(page.as_ref().map_or(&key.external, |p| &p.0)) else {
        return Ok(None);
    };
    let Some(mirror) = Mirror::open(pool).await? else {
        return Ok(None);
    };
    let page_size = Some(music::PAGE_SIZE as i64);

    if let Some((_, offset)) = page {
        if !mirror.has(Relation::Groups.kind()) {
            return Ok(None);
        }
        let groups = mirror
            .list(id, Relation::Groups, page_size, i64::try_from(offset)?)
            .await?;
        let Some(&(total, _)) = groups.first() else {
            return Ok(None);
        };
        return Ok(Some(json!({
            "release-group-count": total,
            "release-group-offset": offset,
            "release-groups": groups.into_iter().map(|(_, item)| item).collect::<Vec<_>>(),
        })));
    }

    if !mirror.has(kind) {
        return Ok(None);
    }
    let Some(mut doc) = mirror.get(kind, id).await? else {
        return Ok(None);
    };
    let (relation, field) = match kind {
        "artist" => (Relation::Groups, "release-groups"),
        "release-group" => (Relation::Releases, "releases"),
        _ => return Ok(Some(doc)),
    };
    if mirror.has(relation.kind()) {
        let linked = mirror.list(id, relation, page_size, 0).await?;
        if !linked.is_empty() {
            doc[field] = linked.into_iter().map(|(_, item)| item).collect();
        }
    }
    Ok(Some(doc))
}

/// Joins that were found and not yet made.
static WAITING: Mutex<Vec<(SourceKey, Claims)>> = Mutex::new(Vec::new());
static JOINING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// How long joins of one artist wait for those of others.
const GATHER: Duration = Duration::from_secs(10);
/// Joins made under one gate.
const TOGETHER: usize = 32;

// Each join needs the whole gate, which waits for every publication under way
// and holds up all new ones. Calls run for many artists at once, so they leave
// their joins here and one of them makes all under one gate. Every join is
// checked again under that gate, as if it were alone.
async fn join_together(
    pool: &PgPool,
    found: Vec<(SourceKey, Claims)>,
    gather: bool,
) -> Result<u64> {
    if found.is_empty() {
        return Ok(0);
    }
    let waiting = || WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    waiting().extend(found);
    let _turn = JOINING.lock().await;
    if waiting().is_empty() {
        // Another call made these.
        return Ok(0);
    }
    if gather {
        tokio::time::sleep(GATHER).await;
    }
    let mut connected = 0;
    let mut failed = Ok(());
    loop {
        let batch: Vec<_> = {
            let mut waiting = waiting();
            let n = waiting.len().min(TOGETHER);
            waiting.drain(..n).collect()
        };
        if batch.is_empty() {
            break;
        }
        // The joins commit first and each record that links to them is rebuilt
        // by itself. Together they held every publication up for longer than
        // a job may run, so the join was rolled back and tried again.
        let mut tx = pool.begin().await?;
        crate::catalog::lock(&mut tx).await?;
        let mut parents = BTreeSet::new();
        for (key, claims) in batch {
            // A savepoint, so that one failure leaves the others.
            let mut one = Connection::begin(&mut *tx).await?;
            match crate::catalog::join_claims(&mut one, &key, &claims).await {
                Ok((joined, linking)) => {
                    one.commit().await?;
                    connected += joined;
                    parents.extend(linking);
                }
                Err(error) => {
                    one.rollback().await?;
                    failed = Err(error);
                }
            }
        }
        tx.commit().await?;
        for parent in parents {
            if let Err(error) = crate::catalog::rebuild_alone(pool, parent).await {
                failed = Err(error);
            }
        }
    }
    failed.map(|()| connected)
}

// Process one keyset page. A co-occurring name is never evidence. Only a
// unique URL in the artist dump can connect independent storefront claims.
pub(crate) async fn link_artists(
    pool: &PgPool,
    artist: Option<Uuid>,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Value> {
    let Some(mirror) = Mirror::open(pool).await? else {
        return Ok(json!({"checked":0,"reason":"no_mirror"}));
    };
    anyhow::ensure!(mirror.has("artist"), "import artists first");
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT c.entity_id,c.value FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired
         WHERE c.kind='artist' AND c.scheme='musicbrainz' AND ($1::uuid IS NULL OR c.entity_id>$1)
           AND EXISTS(SELECT FROM dependency d WHERE d.target=c.entity_id AND ($2::uuid IS NULL OR d.source=$2))
         ORDER BY c.entity_id LIMIT $3",
    )
    .bind(after)
    .bind(artist)
    .bind(limit + 1)
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = rows
        .iter()
        .take(limit as usize)
        .filter_map(|(_, s)| Uuid::parse_str(s).ok())
        .collect();
    let mut docs = Vec::new();
    for chunk in ids.chunks(32) {
        docs.extend(mirror.artists(chunk).await?);
    }
    let mut found = Vec::new();
    for doc in &docs {
        let Some(id) = doc["id"].as_str() else {
            continue;
        };
        if !Uuid::parse_str(id).is_ok_and(|mbid| ids.contains(&mbid)) {
            continue;
        }
        let key = SourceKey::new("musicbrainz", "artist", id, "und");
        let Some(facts) = music::normalize(&key, doc) else {
            continue;
        };
        if facts.ids.len() < 2 {
            continue;
        }
        // Most names have nothing to join, or records that must stay apart.
        // Ask before taking the lock that stops every publication.
        if !crate::catalog::would_join(&mut *pool.acquire().await?, &key, &facts.ids).await? {
            continue;
        }
        found.push((key, facts.ids));
    }
    let connected = join_together(pool, found, artist.is_some()).await?;
    let next = if rows.len() > limit as usize {
        Some(rows[limit as usize - 1].0)
    } else {
        None
    };
    Ok(json!({"checked":ids.len(),"available":docs.len(),"joined":connected,"next":next}))
}
