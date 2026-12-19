//! Fill gaps on the requested record only. Existing receipts (including
//! misses and failures) belong to refresh and retry, never to a page view.
use super::{
    anime_sources, flows,
    model::{Claims, Facts},
    music,
};
use crate::movies::SourceKey;
use anyhow::Result;
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

// The internal client has no bearer token.
pub(super) const ENRICHMENT: Uuid = Uuid::from_u128(0xad16b746_32a0_4362_987a_f978bf4aeb59);

pub(crate) async fn on_read(pool: &PgPool, id: Uuid) {
    if let Err(error) = schedule(pool, id).await {
        tracing::warn!(%id,%error,"could not schedule provider enrichment");
    }
}

async fn schedule(pool: &PgPool, id: Uuid) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    plan_record(&mut conn, id, true).await
}

pub(super) async fn plan(conn: &mut PgConnection, id: Uuid) -> Result<u64> {
    plan_record(conn, id, false).await
}

async fn plan_record(conn: &mut PgConnection, id: Uuid, read: bool) -> Result<u64> {
    let Some((kind, Json(ids))): Option<(String, Json<Claims>)> = sqlx::query_as(
        "SELECT e.kind,jsonb_object_agg(c.scheme,c.value)
        FROM entity e JOIN claim c ON c.entity_id=e.id
        WHERE e.id=$1 AND NOT e.retired AND e.redirect IS NULL
          AND EXISTS (SELECT FROM projection WHERE entity_id=e.id)
        GROUP BY e.kind",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(0);
    };
    if kind == "artist"
        && ids
            .get("musicbrainz")
            .is_some_and(|m| m == &music::VARIOUS_ARTISTS.to_string())
    {
        return Ok(0);
    }
    let mut candidates = Vec::new();
    for section in flows::automatic(&kind) {
        let Some(key) = flows::resolve_key(&kind, &ids, "en-US", section, None) else {
            continue;
        };
        // A primary storefront detail can also be its named section.
        if !candidates.iter().any(|(_, other)| other == &key) {
            candidates.push((section, key));
        }
    }
    let count = enqueue(conn, id, candidates).await?;
    // A worker can gain credentials after an Anime Lists import. Reuse
    // existing cour mappings when the series is next opened or backfilled.
    if read
        && kind == "anime"
        && let Some((tvdb, facts)) = anime_sources::saved(&mut *conn, id).await?
    {
        return Ok(count + mapped(conn, id, &tvdb, &facts).await?);
    }
    Ok(count)
}

pub(super) async fn mapped(
    conn: &mut PgConnection,
    id: Uuid,
    tvdb: &str,
    facts: &Facts,
) -> Result<u64> {
    let mut sections = std::collections::BTreeMap::new();
    for link in facts.links.iter().filter(|l| l.relation == "cour") {
        for (scheme, external) in &link.external_ids {
            let section = format!("{scheme}:{external}");
            if let Some(key) = anime_sources::scoped(facts, tvdb, &section) {
                sections.insert(section, key);
            }
        }
    }
    enqueue(conn, id, sections).await
}

async fn enqueue(
    conn: &mut PgConnection,
    id: Uuid,
    sections: impl IntoIterator<Item = (impl AsRef<str>, SourceKey)>,
) -> Result<u64> {
    let rows: Vec<_> = sections
        .into_iter()
        .map(|(section, key)| {
            serde_json::json!({
                "section": section.as_ref(),
                "provider": key.provider,
                "external": key.external,
                "kind": key.kind,
                "language": key.language,
            })
        })
        .collect();
    if rows.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "INSERT INTO lookup_extra(entity_id,language,section,client_id,provider,cour,deadline)
         SELECT $1,'en-US',p.section,$2,p.provider,
           CASE WHEN p.kind='anime' AND p.section LIKE '%:%' THEN p.external END,'infinity'
         FROM jsonb_to_recordset($3) p(section text,provider text,external text,kind text,language text)
         JOIN provider_gate g ON g.provider=p.provider AND g.automatic AND NOT g.paused
         WHERE NOT EXISTS (SELECT FROM source_record s WHERE (s.provider,s.external,s.kind,s.language)
                         =(p.provider,p.external,p.kind,p.language))
         AND NOT EXISTS (SELECT FROM lookup_extra x WHERE x.entity_id=$1 AND x.section=p.section)
         AND NOT (p.section='watch' AND EXISTS (SELECT FROM source_record s WHERE s.entity_id=$1
            AND s.provider='tmdb' AND coalesce(s.facts,s.document) ? 'watch'))
         AND NOT (p.section='anime_lists' AND EXISTS (SELECT FROM imported_source
            WHERE entity_id=$1 AND provider='anime_lists'))
         ORDER BY p.section ON CONFLICT DO NOTHING")
        .bind(id).bind(ENRICHMENT).bind(Json(rows)).execute(conn).await?.rows_affected())
}

/// Walk published owners in stable batches. No stub or unvisited mirror row
/// can enter the queue, even when the catalogue spans millions of links.
pub(super) async fn backfill(pool: &PgPool, only: Option<Uuid>) -> Result<serde_json::Value> {
    let mut cursor = Uuid::nil();
    let mut checked = 0u64;
    let mut queued = 0u64;
    loop {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT p.entity_id FROM projection p JOIN entity e ON p.entity_id=e.id
           WHERE p.entity_id>$1 AND ($2::uuid IS NULL OR p.entity_id=$2)
           AND NOT e.retired AND e.redirect IS NULL ORDER BY p.entity_id LIMIT 256",
        )
        .bind(cursor)
        .bind(only)
        .fetch_all(pool)
        .await?;
        if ids.is_empty() {
            break;
        }
        for id in ids {
            queued += schedule(pool, id).await?;
            checked += 1;
            cursor = id;
        }
    }
    Ok(serde_json::json!({"checked":checked,"queued":queued}))
}
