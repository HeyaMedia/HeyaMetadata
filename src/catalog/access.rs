//! The user-facing metadata boundary. Search, images, ingestion, rebuilds
//! and provider workers use the passive store and cannot start another plan.
use super::{lookup, model::Claims};
use crate::{archive, movies::SourceKey, musicbrainz};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

// No bearer credential. A digest of zero bytes cannot match a SHA-256 token.
const ENRICHMENT: Uuid = Uuid::from_u128(0xad16b746_32a0_4362_987a_f978bf4aeb59);

/// The snapshot and the saved record use the same read path. Only an
/// explicit artist read can create a plan for outside providers.
pub async fn open_id(pool: &PgPool, requested: Uuid) -> Result<Uuid> {
    resolve_id(pool, requested, true).await
}

/// A crawler may follow an existing alias, but cannot create a record or
/// start enrichment just by walking the public catalogue.
pub(crate) async fn resolve_id(pool: &PgPool, requested: Uuid, enrich: bool) -> Result<Uuid> {
    if requested.is_nil() {
        return Ok(requested);
    }
    // Preserve legacy UUIDs and the tombstones for retired entities. An
    // external identifier can also refer to an unfilled credit or edition.
    let identity: Option<(Uuid, String, bool, Option<String>)> = sqlx::query_as(
        "SELECT e.id,e.kind,e.retired,c.value FROM entity e LEFT JOIN claim c
         ON c.entity_id=e.id AND c.scheme='musicbrainz' WHERE e.id=$1
         UNION ALL
         SELECT e.id,e.kind,e.retired,c.value FROM claim c JOIN entity e ON c.entity_id=e.id
         WHERE c.scheme='musicbrainz' AND c.value=$2 AND c.kind IN ('artist','release_group','release','recording','work')
         LIMIT 1",
    ).bind(requested).bind(requested.to_string()).fetch_optional(pool).await?;
    let (id, kind, mbid) = match identity {
        Some((_, _, true, _)) => return Ok(requested),
        Some((id, _, _, _)) if !enrich => return Ok(id),
        None if !enrich => return Ok(requested),
        Some((id, kind, false, value)) => (Some(id), kind, value.and_then(|s| s.parse().ok())),
        None => {
            let Some(mirror) = musicbrainz::Mirror::published().await? else {
                return Ok(requested);
            };
            let Some(kind) = mirror.kind(requested).await? else {
                return Ok(requested);
            };
            (None, kind.replace('-', "_"), Some(requested))
        }
    };
    let mut resolved = id;
    if let Some(mbid) = mbid
        && musicbrainz::read_enabled()
        && super::music::endpoint(&kind).is_some()
    {
        match publish_snapshot(pool, &kind, mbid).await {
            Ok(Some(owner)) => resolved = Some(owner),
            Ok(None) => {}
            Err(error) if id.is_some() => {
                tracing::warn!(%error, "using saved record without mirror")
            }
            Err(error) => return Err(error),
        }
    }
    let Some(id) = resolved else {
        return Ok(requested);
    };
    if kind == "artist"
        && mbid != Some(super::music::VARIOUS_ARTISTS)
        && let Err(error) = schedule(pool, id).await
    {
        tracing::warn!(%id, %error, "could not schedule artist enrichment");
    }
    Ok(id)
}

async fn publish_snapshot(pool: &PgPool, kind: &str, mbid: Uuid) -> Result<Option<Uuid>> {
    let mut adapter = match kind {
        "artist" => super::music::ARTIST_ADAPTER,
        "release_group" => 2,
        _ => 1,
    };
    let external = mbid.to_string();
    let existing: Option<(Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT entity_id,(state='ready' AND adapter<$3) OR (state='queued' AND document IS NULL)
         FROM source_record WHERE provider='musicbrainz'
         AND kind=$2 AND external=$1 AND language='und'",
    )
    .bind(&external)
    .bind(kind)
    .bind(adapter)
    .fetch_optional(pool)
    .await?;
    if let Some((owner, upgrade)) = existing
        && !(upgrade && musicbrainz::clickhouse_enabled())
    {
        return Ok(owner);
    }
    // The progressive import publishes groups before editions. Re-read
    // those early groups once, when their edition list becomes available.
    if kind == "release_group"
        && !musicbrainz::Mirror::published()
            .await?
            .is_some_and(|m| m.has("release"))
    {
        if let Some((Some(owner), _)) = existing {
            return Ok(Some(owner));
        }
        adapter = 1;
    }
    // No HTTP here. Read the published snapshot outside the publication lock.
    let key = SourceKey::new("musicbrainz", kind, &external, "und");
    let Some(facts) = musicbrainz::facts(pool, &key)
        .await?
        .filter(|f| f.links.len() <= 10_000)
    else {
        return Ok(None);
    };
    let mut tx = pool.begin().await?;
    let generation = Uuid::new_v4();
    // Keep an existing request's generation when the local snapshot can
    // answer it before the worker starts. Never take a running worker's lease.
    let lease: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO source_record AS s(provider,kind,external,language,generation,requested_by,state,deadline,lease_until,adapter)
         VALUES ('musicbrainz',$4,$1,'und',$2,$3,'running',now()+interval '1 minute',now()+interval '1 minute',$5)
         ON CONFLICT (provider,kind,external,language) DO UPDATE SET state='running',
             deadline=excluded.deadline, lease_until=excluded.lease_until,adapter=excluded.adapter
         WHERE (s.adapter<excluded.adapter AND s.state='ready') OR (s.state='queued' AND s.document IS NULL)
         RETURNING generation",
    )
    .bind(&external)
    .bind(generation)
    .bind(ENRICHMENT).bind(kind).bind(adapter)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(lease) = lease
        && !super::publish(&mut tx, &key, lease, &facts, None).await?
    {
        tx.rollback().await?;
        return Ok(None);
    }
    let (owner, ready): (Option<Uuid>, bool) = sqlx::query_as(
        "SELECT entity_id,state='ready' FROM source_record WHERE provider='musicbrainz'
         AND kind=$2 AND external=$1 AND language='und'",
    )
    .bind(&external)
    .bind(kind)
    .fetch_one(&mut *tx)
    .await?;
    if !ready {
        tx.rollback().await?;
        return Ok(owner);
    }
    if let Some(lease) = lease.filter(|g| *g != generation) {
        super::flows::settled(&mut tx, lease).await?;
    }
    tx.commit().await?;
    archive::catalog::drain(pool).await?;
    Ok(owner)
}

async fn schedule(pool: &PgPool, id: Uuid) -> Result<()> {
    // The loopback fixture server normally exposes only the routes for the
    // current manual provider test. Automatic fan-out uses its own fixtures.
    if std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some()
        && !std::env::var("HEYA_METADATA_ENABLED")
            .unwrap_or_default()
            .split(',')
            .any(|v| v.trim() == "fixture_recommendations")
    {
        return Ok(());
    }
    let ids: Claims = sqlx::query_as::<_, (String, String)>(
        "SELECT scheme,value FROM claim c JOIN entity e ON c.entity_id=e.id
         WHERE e.id=$1 AND NOT e.retired AND e.kind='artist'
         AND EXISTS (SELECT FROM projection WHERE entity_id=e.id)",
    )
    .bind(id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    if ids.is_empty() {
        return Ok(());
    }
    // Derive every job from confirmed claims. Existing generations, including
    // failures and negative results, belong to the normal refresh policy.
    let plan: Vec<_> = [
        "artwork",
        "apple",
        "deezer",
        "discography",
        "top_tracks",
        "similar",
        "discogs",
        "wikidata",
        "lastfm",
        "tidal",
        "listenbrainz",
    ]
    .into_iter()
    .filter_map(|section| {
        let key = lookup::section_key("artist", &ids, "en-US", section)?;
        Some(
            serde_json::json!({"section":section, "provider":key.provider,"external":key.external,
             "kind":key.kind,"language":key.language}),
        )
    })
    .collect();
    if plan.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "WITH actor AS (
           INSERT INTO api_client(id,name,token_hash) VALUES ($2,'heya-catalogue',''::bytea)
           ON CONFLICT (id) DO NOTHING
         )
         INSERT INTO lookup_extra(entity_id,language,section,client_id)
         SELECT $1,'en-US',p.section,$2
         FROM jsonb_to_recordset($3) p(section text,provider text,external text,kind text,language text)
         WHERE NOT EXISTS (SELECT FROM source_record s WHERE (s.provider,s.external,s.kind,s.language)
                         =(p.provider,p.external,p.kind,p.language))
         AND NOT EXISTS (SELECT FROM lookup_extra x WHERE x.entity_id=$1 AND x.section=p.section)
         AND (SELECT count(*) FROM (SELECT FROM lookup_extra WHERE client_id=$2 LIMIT 500) a)<500
         ORDER BY p.section ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(ENRICHMENT)
    .bind(sqlx::types::Json(plan))
    .execute(pool)
    .await?;
    Ok(())
}
