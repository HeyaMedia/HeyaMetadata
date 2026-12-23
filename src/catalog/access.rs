//! The user-facing metadata boundary: what a public ID stands for, and what is
//! served for it. A record that is only a name starts its lookup.
use super::{
    enrichment,
    lookup::{self, Decision},
    model::Edition,
    read, translations,
};
use anyhow::Result;
use riverqueue::Client;
use sqlx::PgPool;
use uuid::Uuid;

pub enum Detail {
    Saved(Box<Edition>),
    Lookup(Decision),
    Retired(Option<Uuid>),
    Unknown,
}

/// API and CLI detail reads can start one verified linked lookup. A browser
/// uses the same reference on its protected POST after showing a preview.
pub async fn detail(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    requested: Uuid,
    lang: &str,
) -> Result<Detail> {
    let item: Option<(i32, String)> =
        sqlx::query_as("SELECT id,kind::text FROM items WHERE uuid=$1")
            .bind(requested)
            .fetch_optional(pool)
            .await?;
    let Some((id, kind)) = item else {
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
    if let Err(error) = translations::request(pool, &[requested], lang).await {
        tracing::warn!(%error, "could not request episode translations");
    }
    let published = lookup::record(&mut *pool.acquire().await?, requested)
        .await?
        .is_some_and(|found| found.published);
    // Seasons and episodes come whole with the answer for their series.
    if published {
        enrichment::on_read_item(pool, id).await;
    } else if !matches!(kind.as_str(), "season" | "episode" | "collection") {
        let decision = lookup::select(pool, jobs, actor, requested).await?;
        if matches!(
            decision.state.as_str(),
            "pending" | "failed" | "full" | "paused"
        ) {
            return Ok(Detail::Lookup(decision));
        }
    }
    Ok(match read::records(pool, &[id], lang).await?.pop() {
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
    if requested.is_nil() {
        return Ok(requested);
    }
    let found = lookup::record(&mut *pool.acquire().await?, requested).await?;
    let Some(found) = found else {
        return Ok(requested);
    };
    if enrich {
        enrichment::on_read_item(pool, found.id).await;
    }
    Ok(found.uuid)
}
