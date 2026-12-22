//! Read one bounded slice of the published hierarchy. Never walk artist
//! credits or reciprocal links back to a parent, or queue unrequested stubs.
use super::{enrichment, store};
use crate::archive::{self, ClickHouse, catalog::Row};
use anyhow::{Result, ensure};
use heya_metadata_api::{CatalogBulk, CatalogBulkPage, CatalogBundle, Edition};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

const MAX_RECORDS: usize = 96;
const MAX_BYTES: usize = 4 * 1024 * 1024;

fn follows(item: &CatalogBundle, relation: &str) -> bool {
    use heya_metadata_api::Detail;
    match &item.edition.record.detail {
        Detail::Tv(_) | Detail::Anime(_) => {
            relation == "season"
                || (relation == "episode" && !item.edition.record.counts.contains_key("season"))
        }
        Detail::Season(_) | Detail::AnimeSeason(_) => relation == "episode",
        Detail::Artist(_) => matches!(relation, "release_group" | "release" | "store_release"),
        Detail::ReleaseGroup(_) => matches!(relation, "release" | "store_release"),
        Detail::Release(_) => matches!(relation, "track" | "store_track"),
        _ => false,
    }
}

pub(crate) fn tag(item: &Edition, language: &str) -> String {
    // The stored revision does not change when only the title rule does.
    let kept = item
        .record
        .evidence
        .get("title")
        .is_some_and(|proof| proof.rule == super::store::KEPT_NAME);
    format!(
        "\"{}-{}-{}-{}{}\"",
        item.record.id,
        item.record.language,
        language,
        item.revision,
        if kept { "-n" } else { "" }
    )
}

async fn rows(pool: &PgPool, keys: &[Uuid], language: &str) -> Result<BTreeMap<Uuid, Row>> {
    let rows = if archive::catalog_enabled() {
        archive::catalog::documents(&ClickHouse::connect()?, keys).await?
    } else {
        sqlx::query_as::<_, Row>(
            "SELECT entity_id,language,revision,body::text,links::text,localized::text,names
             FROM projection p JOIN entity e ON e.id=p.entity_id
             WHERE entity_id=ANY($1) AND NOT e.retired AND e.redirect IS NULL",
        )
        .bind(keys)
        .fetch_all(pool)
        .await?
    };
    let rank = |lang: &str| (lang != language, lang != "und", lang != "en-US");
    let mut selected = BTreeMap::<Uuid, Row>::new();
    for row in rows {
        if selected.get(&row.entity_id).is_none_or(|old| {
            (rank(&row.language), &row.language) < (rank(&old.language), &old.language)
        }) {
            selected.insert(row.entity_id, row);
        }
    }
    Ok(selected)
}

pub(crate) async fn read(pool: &PgPool, input: CatalogBulk, lang: &str) -> Result<CatalogBulkPage> {
    if input.queue_missing {
        super::tvdb::materialize(pool, &input.ids).await?;
        if let Err(error) = super::translations::request(pool, &input.ids, lang).await {
            tracing::warn!(%error, "could not request episode translations");
        }
    }
    archive::catalog::drain(pool).await?;
    let mut page = CatalogBulkPage {
        items: Vec::new(),
        pending: BTreeMap::new(),
        busy: Vec::new(),
        unavailable: Vec::new(),
        deferred: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    let mut pending = VecDeque::new();
    for id in input.ids {
        if seen.insert(id) {
            pending.push_back((id, 0));
        }
    }
    let mut bytes = 0;
    let mut checked = 0;
    while !pending.is_empty() && checked < MAX_RECORDS && bytes < MAX_BYTES {
        let count = pending.len().min(32).min(MAX_RECORDS - checked);
        let keys: Vec<_> = pending.iter().take(count).map(|p| p.0).collect();
        let mut selected = rows(pool, &keys, lang).await?;
        for (id, level) in pending.drain(..count).collect::<Vec<_>>() {
            checked += 1;
            let Some(row) = selected.remove(&id) else {
                page.unavailable.push(id);
                continue;
            };
            if row.body.len() + row.links.len() > MAX_BYTES - bytes {
                page.deferred.push(id);
                continue;
            }
            let edition = store::decode_edition(&row, lang)?;
            ensure!(
                edition.record.id == id && edition.revision > 0,
                "invalid catalogue row"
            );
            let item = CatalogBundle {
                etag: tag(&edition, lang),
                edition,
                links: serde_json::from_str(&row.links)?,
            };
            let size = serde_json::to_vec(&item)?.len();
            if size > MAX_BYTES - bytes {
                page.deferred.push(id);
                continue;
            }
            bytes += size;
            if level < input.depth {
                for link in &item.links {
                    if follows(&item, &link.relation)
                        && let Some(child) = link.entity_id
                        && !child.is_nil()
                        && seen.insert(child)
                    {
                        pending.push_back((child, level + 1));
                    }
                }
            }
            if level == 0 {
                enrichment::on_read(pool, id).await;
            }
            page.items.push(item);
        }
    }
    page.deferred.extend(pending.into_iter().map(|(id, _)| id));
    Ok(page)
}
