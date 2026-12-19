//! The user-facing metadata boundary. Search, images, ingestion, rebuilds
//! and provider workers use the passive store and cannot start another plan.
use super::{lookup, model::Claims};
use crate::{archive, movies::SourceKey, musicbrainz};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

// No bearer credential. A digest of zero bytes cannot match a SHA-256 token.
const ENRICHMENT: Uuid = Uuid::from_u128(0xad16b746_32a0_4362_987a_f978bf4aeb59);

/// Resolve either address of an artist, publish local evidence on first use
/// and let the existing provider dispatcher fill missing sections.
pub async fn open_id(pool: &PgPool, requested: Uuid) -> Result<Uuid> {
    if requested.is_nil() {
        return Ok(requested);
    }
    // A real Heya ID (including a retired ID) has precedence over aliases.
    let identity: Option<(String, bool, Option<String>)> = sqlx::query_as(
        "SELECT e.kind,e.retired,c.value FROM entity e LEFT JOIN claim c
         ON c.entity_id=e.id AND c.scheme='musicbrainz' WHERE e.id=$1",
    )
    .bind(requested)
    .fetch_optional(pool)
    .await?;
    let (id, mbid) = match identity {
        Some((kind, false, value)) if kind == "artist" => {
            (Some(requested), value.and_then(|s| s.parse().ok()))
        }
        Some(_) => return Ok(requested),
        None => {
            let linked = if archive::catalog_enabled() {
                let db = archive::ClickHouse::connect()?;
                super::search::identities(&db, std::iter::once(requested))
                    .await?
                    .remove(&("artist".to_owned(), requested))
            } else {
                sqlx::query_scalar(
                    "SELECT entity_id FROM claim JOIN entity ON entity_id=id
                     WHERE claim.kind='artist' AND scheme='musicbrainz' AND value=$1 AND NOT retired",
                ).bind(requested.to_string()).fetch_optional(pool).await?
            };
            (linked, Some(requested))
        }
    };
    let mut resolved = id;
    if let Some(mbid) = mbid
        && musicbrainz::read_enabled()
    {
        match publish_artist(pool, mbid).await {
            Ok(Some(owner)) => resolved = Some(owner),
            Ok(None) => {}
            Err(error) if id.is_some() => {
                tracing::warn!(%error, "using saved artist without mirror")
            }
            Err(error) => return Err(error),
        }
    }
    let Some(id) = resolved else {
        return Ok(requested);
    };
    if let Err(error) = schedule(pool, id).await {
        tracing::warn!(%id, %error, "could not schedule artist enrichment");
    }
    Ok(id)
}

async fn publish_artist(pool: &PgPool, mbid: Uuid) -> Result<Option<Uuid>> {
    let external = mbid.to_string();
    let existing: Option<(Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT entity_id,(state='ready' AND adapter<2) OR (state='queued' AND document IS NULL)
         FROM source_record WHERE provider='musicbrainz'
         AND kind='artist' AND external=$1 AND language='und'",
    )
    .bind(&external)
    .fetch_optional(pool)
    .await?;
    if let Some((owner, upgrade)) = existing
        && !(upgrade && musicbrainz::clickhouse_enabled())
    {
        return Ok(owner);
    }
    // No HTTP here. Read the published snapshot outside the publication lock.
    let key = SourceKey::new("musicbrainz", "artist", &external, "und");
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
         VALUES ('musicbrainz','artist',$1,'und',$2,$3,'running',now()+interval '1 minute',now()+interval '1 minute',2)
         ON CONFLICT (provider,kind,external,language) DO UPDATE SET state='running',
             deadline=excluded.deadline, lease_until=excluded.lease_until,adapter=2
         WHERE (s.adapter<2 AND s.state='ready') OR (s.state='queued' AND s.document IS NULL)
         RETURNING generation",
    )
    .bind(&external)
    .bind(generation)
    .bind(ENRICHMENT)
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
         AND kind='artist' AND external=$1 AND language='und'",
    )
    .bind(&external)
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
