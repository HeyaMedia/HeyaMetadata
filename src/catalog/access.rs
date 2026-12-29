//! The user-facing metadata boundary: what a public ID stands for, and what is
//! served for it. A record that is only a name starts its lookup.
use super::{
    enrichment,
    lookup::{self, Decision},
    model::Edition,
    read, translations,
};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

pub enum Detail {
    Saved(Box<Edition>),
    Lookup(Decision),
    Retired(Option<Uuid>),
    Unknown,
    Limited,
}

/// API and CLI detail reads can start one verified linked lookup. A browser
/// uses the same reference on its protected POST after showing a preview.
pub async fn detail(
    pool: &PgPool,
    ticket: impl FnOnce() -> Option<crate::movies::Ticket>,
    requested: Uuid,
    lang: &str,
    top: bool,
) -> Result<Detail> {
    let item = lookup::find(pool, requested).await?;
    let Some(item) = item.filter(|item| item.uuid == requested) else {
        let gone: Option<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT action,merged_into FROM changes WHERE item_uuid=$1 AND action<>'changed'
             ORDER BY id DESC LIMIT 1",
        )
        .bind(requested)
        .fetch_optional(pool)
        .await?;
        return Ok(match gone {
            Some((_, next)) => Detail::Retired(next),
            None => Detail::Unknown,
        });
    };
    if matches!(item.kind.as_str(), "season" | "episode") {
        translations::request_later(pool, &[requested], lang);
    }
    // Seasons and episodes come whole with the answer for their series.
    if item.published {
        enrichment::on_read_item(pool, item.id);
    } else if !matches!(item.kind.as_str(), "season" | "episode" | "collection")
        && let Some(key) = lookup::primary(&item.api_kind, &item.ids, "en-US")
    {
        // A linked name without a provider ID is already all we can give.
        // Spend a turn only when there is a source to ask.
        let Some(ticket) = ticket() else {
            return Ok(Detail::Limited);
        };
        let decision = lookup::request(pool, ticket, &key, Some(requested), false).await?;
        if matches!(
            decision.state.as_str(),
            "pending" | "failed" | "full" | "paused"
        ) {
            return Ok(Detail::Lookup(decision));
        }
    }
    let found = if top {
        read::top(pool, item.id, lang).await?
    } else {
        read::records(pool, &[item.id], lang).await?.pop()
    };
    Ok(match found {
        Some(found) => Detail::Saved(Box::new(Edition {
            revision: found.revision,
            available_languages: found.languages,
            record: found.record,
        })),
        None => Detail::Unknown,
    })
}

/// The ID that a record is read by. A merged record is found under its
/// successor.
pub async fn open_id(pool: &PgPool, requested: Uuid) -> Result<Uuid> {
    resolve_id(pool, requested, true).await
}

/// A crawler may follow an existing record, but cannot start enrichment just by
/// walking the public catalogue.
pub(crate) async fn resolve_id(pool: &PgPool, requested: Uuid, enrich: bool) -> Result<Uuid> {
    Ok(find(pool, requested, enrich)
        .await?
        .map_or(requested, |found| found.uuid))
}

/// The item with a public ID, or its successor.
pub(crate) async fn find(
    pool: &PgPool,
    requested: Uuid,
    enrich: bool,
) -> Result<Option<lookup::Item>> {
    if requested.is_nil() {
        return Ok(None);
    }
    let found = lookup::find(pool, requested).await?;
    if enrich && let Some(found) = &found {
        enrichment::on_read_item(pool, found.id);
    }
    Ok(found)
}
