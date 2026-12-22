//! Resolve metadata requests independently of the caller's transport.
pub(crate) mod linked;
mod plan;
mod sections;
use super::model::*;
use crate::movies::{self, Admission, SourceKey};
use anyhow::Result;
pub use heya_metadata_api::{Decision, Discovery, Hints, Hit};
pub(super) use plan::{Plan, local_hits, plan};
use riverqueue::Client;
pub use sections::primary;
pub(super) use sections::{automatic, queued_key, section_key, valid_section};
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub(crate) fn name_key(title: &str) -> String {
    title
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

// Only inspect the fixed local shortlist. A strong score still requires selection.
pub(super) async fn rank(
    hints: &Hints,
    pool: &PgPool,
    candidates: &mut [Hit],
    lang: &str,
) -> Result<()> {
    if candidates.len() < 2 {
        return Ok(());
    }
    let ids: Vec<Uuid> = candidates.iter().filter_map(|h| h.id).collect();
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    let ranks:std::collections::BTreeMap<Uuid,i32>=sqlx::query_as::<_,(Uuid,i32)>(
            "SELECT DISTINCT ON(entity_id) entity_id,
                (CASE WHEN $2 IS NOT NULL AND EXISTS (SELECT 1 FROM jsonb_array_elements(links) l
                    WHERE l->>'relation'='artist_credit' AND lower(l->>'title')=lower($2)) THEN 1 ELSE 0 END)
                + (CASE WHEN $3 IS NOT NULL AND EXISTS (SELECT 1 FROM jsonb_array_elements(links) l
                    WHERE l->>'relation'='cast' AND lower(l->>'title')=lower($3)) THEN 1 ELSE 0 END)
                + (CASE WHEN abs((body#>>'{detail,data,duration_ms}')::bigint-$4::bigint)<=2000 THEN 1 ELSE 0 END)
                + (CASE WHEN (body#>>'{counts,track}')::int=$5 THEN 1 ELSE 0 END) AS score
             FROM projection WHERE entity_id=ANY($1)
             ORDER BY entity_id,(language=$6) DESC,(language='und') DESC,language")
             .bind(ids).bind(hints.artist.as_deref()).bind(hints.cast.as_deref()).bind(hints.duration_ms).bind(hints.track_count)
             .bind(lang).fetch_all(&mut *tx).await?.into_iter().collect();
    candidates.sort_by_key(|h| {
        std::cmp::Reverse(
            h.id.and_then(|id| ranks.get(&id).copied())
                .unwrap_or_default(),
        )
    });
    Ok(())
}

pub use heya_metadata_api::locale;

/// "und" lets a reader see a provider's untagged original. Never send it
/// as a language preference to an upstream API.
pub fn read_locale(value: Option<&str>) -> Option<&'static str> {
    if value.is_some_and(|s| s.eq_ignore_ascii_case("und")) {
        Some("und")
    } else {
        locale(value)
    }
}

pub async fn search(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    language: &str,
    year: Option<i32>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Hit>> {
    let q = query.trim().to_lowercase();
    if q.is_empty()
        || q.len() > 256
        || !(1..=100).contains(&limit)
        || !(0..=10000).contains(&offset)
    {
        return Ok(vec![]);
    }
    let aliases = if kind.is_none() || kind == Some("anime") {
        super::search::series_aliases(pool, query).await?
    } else {
        Vec::new()
    };
    if crate::archive::catalog_enabled() {
        return super::search::Query {
            q: query,
            series: &aliases,
            kind: kind.unwrap_or_default(),
            language,
            year,
            limit,
            offset,
            ..Default::default()
        }
        .hits(None)
        .await;
    }
    Ok(sqlx::query_as(
        "WITH candidates AS (
           SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,e.kind,
              coalesce(CASE WHEN p.language<>$3 THEN catalog_text(p.localized,$3,'title')->>'value' END,p.body->>'title') AS title,
              p.body->>'date' AS date, NULL::uuid AS candidate,
              CASE WHEN $1=ANY(names) THEN 0 WHEN p.entity_id=ANY($7) OR $8=ANY(names) THEN 1 ELSE 2 END AS rank
           FROM projection p JOIN entity e ON e.id=p.entity_id
           WHERE NOT e.retired AND e.redirect IS NULL AND ($2 IS NULL OR e.kind=$2)
             AND ($4 IS NULL OR left(p.body->>'date',4)=$4)
             AND (p.entity_id=ANY($7) OR $8=ANY(names) OR EXISTS(SELECT 1 FROM unnest(names) n WHERE strpos(n,$1)>0)
                OR EXISTS(SELECT 1 FROM claim WHERE entity_id=e.id AND lower(value)=$1))
           ORDER BY p.entity_id,(p.language=$3) DESC,(p.language='und') DESC,(p.language='en-US') DESC,p.language)
         SELECT * FROM candidates ORDER BY rank,title,id LIMIT $5 OFFSET $6",
    )
    .bind(q)
    .bind(kind)
    .bind(language)
    .bind(year.map(|v| v.to_string()))
    .bind(limit)
    .bind(offset)
    .bind(aliases)
    .bind(name_key(query))
    .fetch_all(pool)
    .await?)
}

pub fn positive(s: &str) -> bool {
    s.parse::<i64>().is_ok_and(|n| n > 0 && s == n.to_string())
}

pub async fn request(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
) -> Result<Decision> {
    let result = movies::admit(pool, jobs, actor, key, owner, retry, None).await?;
    decision(pool, key, result).await
}
pub async fn decision(pool: &PgPool, key: &SourceKey, result: Admission) -> Result<Decision> {
    Ok(match result {
        Admission::Pending(r) => Decision {
            request_id: Some(r.request_id),
            ..Decision::state("pending")
        },
        Admission::Fresh => {
            let id: Option<Uuid> = sqlx::query_scalar(
                "SELECT entity_id FROM source_record
                WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4",
            )
            .bind(&key.provider)
            .bind(&key.kind)
            .bind(&key.external)
            .bind(&key.language)
            .fetch_one(pool)
            .await?;
            id.map(Decision::matched)
                .unwrap_or_else(|| Decision::state("no_match"))
        }
        Admission::Missing => Decision::state("no_match"),
        Admission::Paused => Decision::state("paused"),
        Admission::Full => Decision::state("full"),
        Admission::Failed => Decision::state("failed"),
        Admission::NotFailed => Decision::state("not_failed"),
    })
}

pub(super) fn valid_evidence(d: &Discovery) -> bool {
    // PostgreSQL text and JSONB reject NUL. Validate before any transport
    // reaches a database query, including the CLI and selected candidates.
    heya_metadata_api::KINDS.contains(&d.kind.as_str())
        && super::books::valid(d)
        && d.ids.len() <= 10
        && d.ids.iter().all(|(k, v)| {
            !k.trim().is_empty()
                && k.len() <= 32
                && !k.contains('\0')
                && !v.trim().is_empty()
                && v.len() <= 128
                && !v.contains('\0')
        })
        && d.query
            .as_deref()
            .is_none_or(|q| !q.trim().is_empty() && q.len() <= 256 && !q.contains('\0'))
        && d.hints.as_ref().is_none_or(|h| h.valid())
}

pub async fn discover(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    d: &Discovery,
) -> Result<Decision> {
    let Some(lang) = locale(d.language.as_deref()) else {
        return Ok(Decision::state("invalid"));
    };
    if !valid_evidence(d) {
        return Ok(Decision::state("invalid"));
    }
    // Our own records come first. Without an agreeing one, ask a provider.
    let local = local_hits(pool, d, lang).await?;
    if !d.ids.is_empty() {
        crate::archive::catalog::drain(pool).await?;
    }
    let mut next = plan(&mut *pool.acquire().await?, d, lang, local).await?;
    if let Plan::Fetch(mut key) = next {
        let mut followed = false;
        while key.kind.starts_with("search_") {
            let decision = request(pool, jobs, actor, &key, None, false).await?;
            if decision.state == "no_match"
                && let Some(following) = super::store_search::after(pool, &key).await?
            {
                key = following;
                followed = true;
                continue;
            }
            return super::candidates::saved(pool, actor, &key, decision).await;
        }
        let decision = request(pool, jobs, actor, &key, None, false).await?;
        // The fallback chose this record. Replanning the text would search again.
        if followed {
            crate::archive::catalog::drain(pool).await?;
            if let Some(id) = decision.entity_id {
                super::enrichment::on_read(pool, id).await;
            }
            return Ok(decision);
        }
        if decision.entity_id.is_none() {
            return Ok(decision);
        }
        // A concurrent publication can win between planning and admission.
        // Check every submitted ID even on a provider cache hit.
        crate::archive::catalog::drain(pool).await?;
        next = plan(&mut *pool.acquire().await?, d, lang, Vec::new()).await?;
    }
    Ok(match next {
        Plan::Ready(id) => {
            super::enrichment::on_read(pool, id).await;
            Decision::matched(id)
        }
        Plan::Select(candidates) => Decision {
            candidates,
            ..Decision::state("needs_selection")
        },
        Plan::Invalid => Decision::state("invalid"),
        Plan::NoMatch | Plan::Fetch(_) => Decision::state("no_match"),
    })
}

pub async fn ensure_section(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    id: Uuid,
    lang: &str,
    section: &str,
    retry: bool,
) -> Result<Decision> {
    // Follow published aliases just as a detail read would. Validating an
    // explicit request must not start unrelated jobs or import a new record.
    let id = super::access::resolve_id(pool, id, false).await?;
    let Some(item) = super::read(pool, id, lang).await? else {
        if section == "detail"
            && !retry
            && let Some(link) = linked::find(pool, None, id).await?
        {
            return link.request_in(pool, jobs, actor, lang).await;
        }
        if section == "detail"
            && !retry
            && let Some(decision) = super::found::request(pool, jobs, actor, id, lang).await?
        {
            return Ok(decision);
        }
        return Ok(Decision::state("not_found"));
    };
    let kind: String = sqlx::query_scalar("SELECT kind FROM entity WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let ids = &item.record.ids;
    if section == "watch"
        && !retry
        && item.record.watch.is_some()
        && super::watch::fresh(pool, id).await?
    {
        return Ok(Decision::matched(id));
    }
    let key = match section {
        scoped if kind == "anime" && scoped.contains(':') => {
            super::anime_sources::key(pool, id, ids, scoped).await?
        }
        _ => section_key(&kind, ids, lang, section),
    };
    let Some(key) = key else {
        return Ok(Decision::state("invalid"));
    };
    if let Some((_, offset)) = super::music::group_address(&key)
        && offset > 0
        && (offset
            > item
                .record
                .metrics
                .get("musicbrainz.release_groups.through")
                .copied()
                .unwrap_or(0)
            || offset
                >= item
                    .record
                    .metrics
                    .get("musicbrainz.release_groups.total")
                    .copied()
                    .unwrap_or(0))
    {
        return Ok(Decision::state("invalid"));
    }
    request(pool, jobs, actor, &key, Some(id), retry).await
}
