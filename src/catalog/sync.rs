//! A cursor advances in commit order. A batch compares both locale and revision
//! so switching from a fallback to an equally numbered translation is visible.
pub use heya_metadata_api::{Batch, BatchStatus, Change, ChangePage, Cursor, Known};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

// Read the stream boundaries and the page in one snapshot. A concurrent
// cleanup or publication must never put the returned cursor outside the page.
#[derive(sqlx::FromRow)]
pub(super) struct Stream {
    pub id: Uuid,
    pub head: i64,
    floor: i64,
}

impl Stream {
    pub async fn snapshot(pool: &PgPool) -> sqlx::Result<super::Tx<'static>> {
        pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
    }

    // Only a new reader can start at the retention floor. A returning
    // reader must reconcile if it missed an event or the stream was reset.
    pub fn start(&self, cursor: &Cursor) -> Option<i64> {
        let after = cursor.after.unwrap_or_default();
        match cursor.stream_id {
            None if after == 0 => Some(self.floor),
            Some(id) if id == self.id && (self.floor..=self.head).contains(&after) => Some(after),
            _ => None,
        }
    }
}

pub async fn changes(pool: &PgPool, cursor: &Cursor) -> sqlx::Result<Option<ChangePage>> {
    let mut tx = Stream::snapshot(pool).await?;
    let stream: Stream = sqlx::query_as("SELECT id,head,floor FROM stream")
        .fetch_one(&mut *tx)
        .await?;
    let Some(after) = stream.start(cursor) else {
        return Ok(None);
    };
    let changes: Vec<Change> = sqlx::query_as(
        "SELECT seq,entity_id,language,revision,action,target FROM catalog_change
         WHERE seq>$1 ORDER BY seq LIMIT $2",
    )
    .bind(after)
    .bind(cursor.page_size())
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    crate::archive::catalog::ensure_delivery(pool).await?;
    Ok(Some(ChangePage {
        stream_id: stream.id,
        head: stream.head,
        next: changes.last().map_or(after, |c| c.seq),
        changes,
    }))
}

pub async fn batch(pool: &PgPool, lang: &str, items: &[Known]) -> sqlx::Result<Vec<BatchStatus>> {
    sqlx::query_as("SELECT k.id,p.language,p.revision,e.redirect AS target,
        CASE WHEN e.redirect IS NOT NULL THEN 'redirect' WHEN e.retired THEN 'deleted'
             WHEN p.revision IS NULL THEN 'unknown'
             WHEN p.revision=k.revision AND p.language=coalesce(k.language,$2) THEN 'unchanged'
             ELSE 'changed' END AS state
        FROM ROWS FROM (jsonb_to_recordset($1) AS (id uuid,language text,revision bigint)) WITH ORDINALITY AS k
        LEFT JOIN entity e ON e.id=k.id
        LEFT JOIN LATERAL (SELECT language,revision FROM projection WHERE entity_id=k.id
             ORDER BY (language=$2) DESC,(language='und') DESC,(language='en-US') DESC,language LIMIT 1) p ON true
        ORDER BY k.ordinality").bind(Json(items)).bind(lang).fetch_all(pool).await
}
