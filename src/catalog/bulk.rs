//! Read one bounded slice of the published hierarchy. Never walk artist
//! credits or reciprocal links back to a parent, or queue unrequested stubs.
use super::{enrichment, model::Edition, read, translations};
use anyhow::Result;
use heya_metadata_api::{CatalogBulk, CatalogBulkPage, CatalogBundle};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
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
    format!(
        "\"{}-{}-{}-{}\"",
        item.record.id, item.record.language, language, item.revision
    )
}

async fn records(pool: &PgPool, keys: &[Uuid], lang: &str) -> Result<HashMap<Uuid, read::Stored>> {
    let ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM items WHERE uuid=ANY($1)")
        .bind(keys)
        .fetch_all(pool)
        .await?;
    Ok(read::records(pool, &ids, lang)
        .await?
        .into_iter()
        .map(|found| (found.record.id, found))
        .collect())
}

pub(crate) async fn read(pool: &PgPool, input: CatalogBulk, lang: &str) -> Result<CatalogBulkPage> {
    if input.queue_missing
        && let Err(error) = translations::request(pool, &input.ids, lang).await
    {
        tracing::warn!(%error, "could not request episode translations");
    }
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
        let mut selected = records(pool, &keys, lang).await?;
        for (id, level) in pending.drain(..count).collect::<Vec<_>>() {
            checked += 1;
            let Some(found) = selected.remove(&id) else {
                page.unavailable.push(id);
                continue;
            };
            let edition = Edition {
                revision: found.revision,
                available_languages: found.languages,
                record: found.record,
            };
            let item = CatalogBundle {
                etag: tag(&edition, lang),
                edition,
                links: found.links,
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
                enrichment::on_read_item(pool, found.item_id).await;
            }
            page.items.push(item);
        }
    }
    page.deferred.extend(pending.into_iter().map(|(id, _)| id));
    Ok(page)
}
