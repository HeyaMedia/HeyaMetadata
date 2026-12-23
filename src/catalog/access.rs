//! The user-facing metadata boundary. Search, images, ingestion, rebuilds
//! and provider workers use the passive store and cannot start another plan.
use super::{
    enrichment::{self, ENRICHMENT},
    lookup,
    model::Edition,
};
use crate::{archive, movies::SourceKey, musicbrainz};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

pub enum Detail {
    Saved(Box<Edition>),
    Lookup(lookup::Decision),
    Retired(Option<Uuid>),
    Unknown,
}

/// API and CLI detail reads can start one verified linked lookup. A browser
/// uses the same reference on its protected POST after showing a preview.
pub async fn detail(
    pool: &PgPool,
    jobs: &riverqueue::Client,
    actor: Uuid,
    requested: Uuid,
    lang: &str,
) -> Result<Detail> {
    let id = open_id(pool, requested).await?;
    if let Err(error) = super::translations::request(pool, &[id], lang).await {
        tracing::warn!(%error, "could not request episode translations");
    }
    if let Some(item) = super::read(pool, id, lang).await? {
        return Ok(Detail::Saved(Box::new(item)));
    }
    let retired: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT redirect FROM entity WHERE id=$1 AND retired")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    if let Some(redirect) = retired {
        return Ok(Detail::Retired(redirect));
    }
    let decision = if let Some(link) = lookup::linked::find(pool, None, id).await? {
        link.request(pool, jobs, actor).await?
    } else if let Some(decision) = super::found::request(pool, jobs, actor, id, lang).await? {
        decision
    } else {
        return Ok(Detail::Unknown);
    };
    // A worker can commit between the initial read and queue admission.
    if decision.entity_id == Some(id)
        && let Some(item) = super::read(pool, id, lang).await?
    {
        return Ok(Detail::Saved(Box::new(item)));
    }
    Ok(match decision.state.as_str() {
        "pending" | "failed" | "full" | "paused" => Detail::Lookup(decision),
        _ => Detail::Unknown,
    })
}

/// The snapshot and the saved record use the same read path.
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
            let Some(mirror) = musicbrainz::Mirror::published(pool).await? else {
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
        let opened = if super::served::ON {
            super::store::open_mirrored(pool, &kind, mbid).await
        } else {
            publish_snapshot(pool, &kind, mbid).await
        };
        match opened {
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
    enrichment::on_read(pool, id).await;
    Ok(id)
}

/// Prefer a recording already published inside a release. A later lookup
/// can also fill an expired or throttled source from the mirror without
/// retrying the upstream request or changing an earlier client's result.
pub(super) async fn prepare_music(
    pool: &PgPool,
    actor: Uuid,
    intent: Uuid,
    kind: &str,
    external: &str,
) -> Result<()> {
    if !musicbrainz::read_enabled() || super::music::endpoint(kind).is_none() {
        return Ok(());
    }
    let Ok(mbid) = Uuid::parse_str(external) else {
        return Ok(());
    };
    let eligible: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM lookup_request WHERE client_id=$3 AND intent=$4)
           AND NOT EXISTS (SELECT FROM claim c JOIN entity e ON e.id=c.entity_id
               WHERE c.kind=$1 AND c.scheme='musicbrainz' AND c.value=$2 AND e.retired)
           AND coalesce((SELECT s.state='failed' AND s.error_code IN ('expired','rate_limited')
                                AND s.document IS NULL FROM source_record s
                WHERE s.provider='musicbrainz' AND s.kind=$1 AND s.external=$2 AND s.language='und'),
                $1='recording')",
    )
    .bind(kind)
    .bind(external)
    .bind(actor)
    .bind(intent)
    .fetch_one(pool)
    .await?;
    if eligible {
        publish_snapshot(pool, kind, mbid).await?;
    }
    Ok(())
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
             OR (state='failed' AND error_code IN ('expired','rate_limited') AND document IS NULL)
         FROM source_record WHERE provider='musicbrainz'
         AND kind=$2 AND external=$1 AND language='und'",
    )
    .bind(&external)
    .bind(kind)
    .bind(adapter)
    .fetch_optional(pool)
    .await?;
    if let Some((owner, upgrade)) = existing
        && !upgrade
    {
        return Ok(owner);
    }
    // The progressive import publishes groups before editions. Re-read
    // those early groups once, when their edition list becomes available.
    if kind == "release_group"
        && !musicbrainz::Mirror::published(pool)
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
            OR (s.state='failed' AND s.error_code IN ('expired','rate_limited') AND s.document IS NULL)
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
