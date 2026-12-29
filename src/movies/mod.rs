//! Requests to providers, the worker that sends them, and the TMDB movie API.
pub use heya_metadata_api::{Movie, Progress, Receipt, Snapshot};
pub(crate) mod clips;
mod login;
mod provider;
pub(crate) mod turns;
pub(crate) mod video;
mod worker;

use anyhow::{Context, Result};
use sqlx::PgPool;
use uuid::Uuid;

pub use crate::sources::SourceKey;
pub use provider::Provider;
pub(crate) use provider::{Outcome, answered, only};
pub(crate) use worker::turn;
pub use worker::{
    announce_release_types, park_abandoned, picture_votes, queue_artist_lists, reapply,
    release_types, reparse, run, shop_dates,
};

use crate::sources;

/// The identity our AniDB allowance is tied to. Send it on every AniDB request.
pub(crate) const ANIDB_USER_AGENT: &str = "heya-media/1.0 anidb-titles-sync";

#[derive(Clone, Debug)]
pub struct Key {
    pub id: i64,
    pub language: String,
}

impl Key {
    pub fn new(id: i64, language: &str) -> Option<Self> {
        let language = heya_metadata_api::locale(Some(language))?;
        (id > 0).then(|| Self {
            id,
            language: language.to_owned(),
        })
    }
    fn source(&self) -> SourceKey {
        SourceKey::new("tmdb", "movie", &self.id.to_string(), &self.language)
    }
}

/// The last movie answer, in the shape that TMDB sent it.
pub async fn get(pool: &PgPool, key: &Key) -> Result<Option<(Snapshot, bool)>> {
    let source = key.source();
    let mut conn = pool.acquire().await?;
    let Some(status) = sources::status(&mut conn, &source).await? else {
        return Ok(None);
    };
    let Some(body) = sources::body(&mut conn, status.id).await? else {
        return Ok(None);
    };
    let revision: i64 = sqlx::query_scalar(
        "SELECT coalesce(floor(extract(epoch FROM changed_at)*1000),1)::bigint
         FROM sources WHERE id=$1",
    )
    .bind(status.id)
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    let Outcome::Found(payload) = answered(&body, &source) else {
        return Ok(None);
    };
    if let Some(item) = status.item_id {
        crate::catalog::enrichment::on_read_item(pool, item);
    }
    Ok(Some((
        Snapshot {
            language: key.language.clone(),
            revision,
            movie: payload.movie.context("movie answer without a movie")?,
        },
        status.fresh && status.state == "ready",
    )))
}

pub async fn progress(pool: &PgPool, request: Uuid) -> Result<Option<Progress>> {
    Ok(progress_batch(pool, &[request]).await?.remove(&request))
}

/// Resolve lookup receipts together by their random IDs.
pub async fn progress_batch(
    pool: &PgPool,
    requests: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, Progress>> {
    #[derive(sqlx::FromRow)]
    struct Entry {
        id: Uuid,
        #[sqlx(flatten)]
        progress: Progress,
    }
    let rows = sqlx::query_as::<_, Entry>(
        "SELECT l.id,
            CASE l.state WHEN 'pending' THEN
                   CASE WHEN bool_or(s.state='running') THEN 'running' ELSE 'queued' END
                 WHEN 'no_match' THEN 'missing' WHEN 'failed' THEN 'failed' ELSE 'ready' END AS state,
            coalesce(max(s.attempts),0)::int AS attempts,
            coalesce(floor(extract(epoch FROM max(s.changed_at))*1000),0)::bigint AS revision,
            l.error AS error_code,
            i.uuid AS entity_id
         FROM lookups l
         LEFT JOIN lookup_sections w ON w.lookup_id=l.id
         LEFT JOIN sources s ON s.id=w.source_id
         LEFT JOIN items i ON i.id=l.item_id
         WHERE l.id=ANY($1)
         GROUP BY l.id,i.uuid",
    )
    .bind(requests)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.id, row.progress)).collect())
}

pub async fn explain(pool: &PgPool, key: &Key) -> Result<Option<Progress>> {
    let source = key.source();
    let mut conn = pool.acquire().await?;
    let Some(status) = sources::status(&mut conn, &source).await? else {
        return Ok(None);
    };
    Ok(sqlx::query_as(
        "SELECT i.uuid AS entity_id,
            CASE s.state WHEN 'waiting' THEN 'queued' ELSE s.state END AS state,
            s.attempts::int AS attempts,
            coalesce(floor(extract(epoch FROM s.changed_at)*1000),0)::bigint AS revision,
            s.error AS error_code
         FROM sources s LEFT JOIN items i ON i.id=s.item_id WHERE s.id=$1",
    )
    .bind(status.id)
    .fetch_optional(&mut *conn)
    .await?)
}

#[derive(Debug)]
pub enum Admission {
    Fresh,
    Pending(Receipt),
    Missing,
    Failed,
    Paused,
    Full,
    NotFailed,
}

/// Website and maintenance work needs no lookup receipt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ticket {
    Internal,
    Receipt,
}

pub async fn ensure(pool: &PgPool, ticket: Ticket, key: &Key, retry: bool) -> Result<Admission> {
    admit(pool, ticket, &key.source(), None, retry).await
}

/// Ask for one source. `owner` is the public ID of the item that it describes.
/// An internal caller is the service itself and gets no receipt.
pub async fn admit(
    pool: &PgPool,
    ticket: Ticket,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
) -> Result<Admission> {
    let mut tx = pool.begin().await?;
    let current = sources::status(&mut tx, key).await?;
    if retry && current.as_ref().is_none_or(|s| s.state != "failed") {
        return Ok(Admission::NotFailed);
    }
    let joins = match &current {
        // Nobody waits for this one: the earlier answer serves.
        Some(s) if s.again => {
            sources::request(
                &mut tx,
                None,
                &key.provider,
                &key.kind,
                &key.external,
                &key.language,
            )
            .await?;
            tx.commit().await?;
            return Ok(Admission::Fresh);
        }
        Some(s) if s.state == "ready" && s.fresh => return Ok(Admission::Fresh),
        Some(s) if s.state == "missing" && s.fresh => return Ok(Admission::Missing),
        Some(s) if s.state == "failed" && !s.stale && !retry => return Ok(Admission::Failed),
        Some(s) => matches!(s.state.as_str(), "waiting" | "running"),
        None => false,
    };
    if !joins {
        if !sources::enabled(&mut tx, &key.provider).await? {
            return Ok(Admission::Paused);
        }
        if crate::limits::full(crate::limits::open(&mut tx).await?) {
            return Ok(Admission::Full);
        }
    }
    let item = match owner {
        Some(id) => crate::items::by_uuid(&mut tx, &[id]).await?.remove(&id),
        None => None,
    };
    let source = sources::request(
        &mut tx,
        item,
        &key.provider,
        &key.kind,
        &key.external,
        &key.language,
    )
    .await?;
    if retry {
        sqlx::query(
            "UPDATE sources SET state='waiting',attempts=0,error=NULL,retry_at=now() WHERE id=$1",
        )
        .bind(source)
        .execute(&mut *tx)
        .await?;
    }
    sources::urgent(&mut tx, source).await?;
    let request_id = if ticket == Ticket::Internal {
        Uuid::nil()
    } else {
        crate::catalog::flows::receipt(&mut tx, key, source).await?
    };
    tx.commit().await?;
    crate::limits::remember_pending(request_id);
    Ok(Admission::Pending(Receipt { request_id }))
}
