use super::{ApiError, Link, PgPool, Saved, Uuid, music};
use crate::musicbrainz::Mirror;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn parse_id(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok().filter(|id| !id.is_nil())
}

pub(super) fn target_id(link: &Link) -> Option<Uuid> {
    let target = link.target.as_ref()?;
    if target.kind != "artist" || target.scheme != "musicbrainz" {
        return None;
    }
    parse_id(&target.value)
}

pub(super) async fn raw(pool: &PgPool, mbid: Uuid) -> anyhow::Result<Option<Value>> {
    let Some(mirror) = Mirror::published(pool).await?.filter(|m| m.has("artist")) else {
        return Ok(None);
    };
    mirror.get("artist", mbid).await
}

pub(super) async fn relationships(pool: &PgPool, center: &mut Saved) -> Result<(), ApiError> {
    let Some(mbid) = center.mbid else {
        return Ok(());
    };
    match raw(pool, mbid).await {
        Ok(Some(doc)) => {
            let links: Vec<_> = music::relationship_links(&doc)
                .into_iter()
                .filter(|link| link.relation == "artist")
                .collect();
            let ids = target_ids(pool, &links).await?;
            merge(&mut center.links, links, &ids);
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "MusicBrainz artist mirror unavailable"),
    }
    Ok(())
}

pub(super) async fn target_ids(
    pool: &PgPool,
    links: &[Link],
) -> Result<BTreeMap<Uuid, Uuid>, ApiError> {
    let ids: BTreeSet<_> = links.iter().filter_map(target_id).collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let values: Vec<_> = ids.iter().map(Uuid::to_string).collect();
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT c.value,c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id
         WHERE c.kind='artist' AND c.scheme='musicbrainz' AND c.value=ANY($1) AND NOT e.retired",
    )
    .bind(values)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(rows
        .into_iter()
        .filter_map(|(value, id)| Some((parse_id(&value)?, id)))
        .collect())
}

fn occurrence(link: &Link) -> Option<(Uuid, Option<String>, Option<String>)> {
    (link.relation == "artist").then_some(())?;
    Some((target_id(link)?, link.role.clone(), link.date.clone()))
}

// Keep saved artwork and provider data. Fold an identical mirror occurrence by
// MBID, role and begin date, while retaining each distinct relationship.
pub(super) fn merge(saved: &mut Vec<Link>, fresh: Vec<Link>, ids: &BTreeMap<Uuid, Uuid>) {
    let mut seen: BTreeSet<_> = saved.iter().filter_map(occurrence).collect();
    for mut item in fresh {
        if let Some(occurrence) = occurrence(&item)
            && seen.insert(occurrence)
        {
            item.entity_id = target_id(&item).and_then(|mbid| ids.get(&mbid).copied());
            saved.push(item);
        }
    }
    for item in saved.iter_mut().filter(|item| item.entity_id.is_none()) {
        item.entity_id = target_id(item).and_then(|mbid| ids.get(&mbid).copied());
    }
}
