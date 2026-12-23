//! A linked request is derived from a live parent and a matching claim.
//! No caller can supply a provider URL or an unverified external ID.
use super::{Decision, SourceKey};
use crate::catalog::{enrichment, model::Link};
use anyhow::Result;
use riverqueue::Client;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub(crate) struct Reference {
    id: Uuid,
    pub parent: Uuid,
    pub title: String,
    pub link: sqlx::types::Json<Link>,
    saved: bool,
}

impl Reference {
    pub fn key(&self) -> Option<SourceKey> {
        self.key_in("en-US")
    }

    fn key_in(&self, lang: &str) -> Option<SourceKey> {
        let target = self.link.target.as_ref()?;
        super::primary(
            &target.kind,
            &[(target.scheme.clone(), target.value.clone())].into(),
            lang,
        )
    }
}

/// Choose a single linked album edition. Recheck the live parent on POST.
/// An unavailable edition must not block other verified editions.
pub(crate) async fn edition(
    pool: &PgPool,
    parent: Uuid,
    choices: &[Uuid],
    providers: &[&str],
) -> Result<Option<Uuid>> {
    if choices.is_empty() {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "SELECT c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired
         JOIN dependency d ON d.target=e.id AND d.source=$2
         WHERE c.entity_id=ANY($1) AND c.kind='release' AND c.scheme=ANY($3)
           AND NOT EXISTS(SELECT FROM projection WHERE entity_id=c.entity_id)
           AND NOT EXISTS(SELECT FROM source_record s WHERE s.kind=c.kind AND s.provider=c.scheme
                        AND s.external=c.value AND s.state IN ('failed','missing'))
         ORDER BY array_position($3,c.scheme),array_position($1,c.entity_id) LIMIT 1",
    )
    .bind(choices)
    .bind(parent)
    .bind(providers)
    .fetch_optional(pool)
    .await?)
}

pub(crate) async fn find(
    pool: &PgPool,
    parent: Option<Uuid>,
    id: Uuid,
) -> Result<Option<Reference>> {
    Ok(find_many(pool, parent, &[id]).await?.pop())
}

async fn find_many(pool: &PgPool, parent: Option<Uuid>, ids: &[Uuid]) -> Result<Vec<Reference>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Only the child and its immediate parents can verify this edge. Loading
    // siblings or a three-hop graph can exceed the relationship scope on a
    // single prolific artist or a long-running series.
    let owners: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.source FROM dependency d JOIN entity e ON e.id=d.source
         WHERE d.target=ANY($1) AND ($2::uuid IS NULL OR d.source=$2)
           AND NOT e.retired AND e.redirect IS NULL
         GROUP BY d.source,e.kind ORDER BY e.kind IN ('artist','person'),d.source
         LIMIT CASE WHEN cardinality($1)>1 THEN 257 END",
    )
    .bind(ids)
    .bind(parent)
    .fetch_all(pool)
    .await?;
    if ids.len() > 1 && owners.len() > 256 {
        return Ok(Vec::new());
    }
    // One parent that still has the link is enough. A known artist has hundreds
    // of parents, and each is a whole record to build.
    let mut found: Vec<Reference> = Vec::new();
    for owners in owners.chunks(4) {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| !found.iter().any(|link| link.id == *id))
            .collect();
        if missing.is_empty() {
            break;
        }
        found.extend(verified(pool, parent, owners, &missing).await?);
    }
    Ok(found)
}

async fn verified(
    pool: &PgPool,
    parent: Option<Uuid>,
    owners: &[Uuid],
    ids: &[Uuid],
) -> Result<Vec<Reference>> {
    let mut owners: Vec<Uuid> = owners.iter().chain(ids).copied().collect();
    owners.sort_unstable();
    owners.dedup();
    let mut snapshot = crate::archive::catalog::linked_scope(pool, &owners, ids).await?;
    sqlx::query_as(
        "SELECT DISTINCT ON (d.target) d.target AS id,p.entity_id AS parent,p.body->>'title' AS title,l AS link,
            EXISTS(SELECT FROM projection WHERE entity_id=d.target) AS saved
        FROM dependency d JOIN projection p ON p.entity_id=d.source
        JOIN entity e ON e.id=d.target AND NOT e.retired AND e.redirect IS NULL
        JOIN entity owner ON owner.id=d.source AND NOT owner.retired AND owner.redirect IS NULL
        CROSS JOIN LATERAL jsonb_array_elements(p.links) l
        JOIN claim c ON c.entity_id=e.id AND c.scheme=l#>>'{target,scheme}'
            AND c.value=l#>>'{target,value}' AND c.kind=l#>>'{target,kind}'
        WHERE ($1::uuid IS NULL OR d.source=$1) AND d.target=ANY($2) AND l->>'entity_id'=d.target::text
        ORDER BY d.target,(l->>'relation'='episode') DESC,(p.language='en-US') DESC,(p.language='und') DESC,p.entity_id,p.language,l#>>'{target,scheme}'",
    )
    .bind(parent)
    .bind(ids)
    .fetch_all(&mut *snapshot)
    .await
    .map_err(Into::into)
}

/// Verify all requested roots together. The same per-provider admission gate
/// handles each verified edge and joins any work that is already in flight.
pub(crate) async fn enqueue_missing(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    roots: &[Uuid],
    page: &mut heya_metadata_api::CatalogBulkPage,
) -> Result<()> {
    let missing: Vec<_> = page
        .unavailable
        .iter()
        .copied()
        .filter(|id| roots.contains(id))
        .collect();
    for link in find_many(pool, None, &missing).await? {
        if link.saved {
            continue;
        }
        let decision = link.request(pool, jobs, actor).await?;
        match (decision.state.as_str(), decision.request_id) {
            ("pending", Some(receipt)) => {
                page.pending.insert(link.id, receipt);
            }
            ("full" | "paused", _) => page.busy.push(link.id),
            _ => continue,
        }
        page.unavailable.retain(|id| *id != link.id);
    }
    Ok(())
}

impl Reference {
    pub async fn request(&self, pool: &PgPool, jobs: &Client, actor: Uuid) -> Result<Decision> {
        self.request_in(pool, jobs, actor, "en-US").await
    }

    pub(super) async fn request_in(
        &self,
        pool: &PgPool,
        jobs: &Client,
        actor: Uuid,
        lang: &str,
    ) -> Result<Decision> {
        if self.saved {
            enrichment::on_read(pool, self.id).await;
            return Ok(Decision::matched(self.id));
        }
        let Some(key) = self.key_in(lang) else {
            return Ok(Decision::state("invalid"));
        };
        if key.provider == "tvdb"
            && key.kind.ends_with("episode")
            && crate::catalog::tvdb::materialize(pool, &[self.id]).await? > 0
        {
            crate::archive::catalog::drain(pool).await?;
            return Ok(Decision::matched(self.id));
        }
        let decision = super::request(pool, jobs, actor, &key, Some(self.id), false).await?;
        if decision.entity_id.is_some_and(|id| id != self.id) {
            return Ok(Decision::state("no_match"));
        }
        Ok(decision)
    }

    /// Check publication without scheduling work. A ready receipt can precede
    /// ClickHouse delivery, so wait for the linked record to be visible.
    pub async fn status(&self, pool: &PgPool) -> Result<String> {
        if self.saved {
            return Ok("ready".into());
        }
        let Some(key) = self.key() else {
            return Ok("invalid".into());
        };
        let state: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN state IN ('queued','running') THEN 'pending'
            WHEN state='ready' AND entity_id=$5 THEN 'ready'
            WHEN state='missing' THEN 'no_match' ELSE 'failed' END
         FROM source_record WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
        )
        .bind(key.provider)
        .bind(key.kind)
        .bind(key.external)
        .bind(key.language)
        .bind(self.id)
        .fetch_optional(pool)
        .await?;
        if state.as_deref() != Some("ready") {
            return Ok(state.unwrap_or_else(|| "unknown".into()));
        }
        crate::archive::catalog::drain(pool).await?;
        let visible = find(pool, Some(self.parent), self.id)
            .await?
            .is_some_and(|r| r.saved);
        Ok(if visible { "ready" } else { "pending" }.into())
    }
}
