//! Optional local evidence for the existing provider pipeline. A miss or
//! unsupported source key falls back to the normal, rate-limited request.
use super::pg::{Mirror, Relation};
use crate::{
    catalog::{model::Facts, music},
    movies::SourceKey,
};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgPool;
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
    let Some(mirror) = Mirror::published(pool).await? else {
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
