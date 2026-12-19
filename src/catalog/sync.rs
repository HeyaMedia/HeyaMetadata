//! A cursor advances in commit order. A batch compares both locale and revision
//! so switching from a fallback to an equally numbered translation is visible.
pub use heya_metadata_api::{Batch, BatchStatus, Change, ChangePage, Cursor, Known};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

pub async fn changes(pool: &PgPool, cursor: &Cursor) -> sqlx::Result<Option<ChangePage>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (stream_id, head, floor): (Uuid, i64, i64) =
        sqlx::query_as("SELECT id,head,floor FROM stream")
            .fetch_one(&mut *tx)
            .await?;
    let after = cursor.after.unwrap_or_default();
    if cursor
        .stream_id
        .is_some_and(|id| id != stream_id || after < floor)
        || after > head
    {
        return Ok(None);
    }
    let after = after.max(floor);
    let changes:Vec<Change>=sqlx::query_as("SELECT seq,entity_id,language,revision,action,target FROM catalog_change WHERE seq>$1 ORDER BY seq LIMIT $2")
        .bind(after).bind(cursor.limit.unwrap_or(100)).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let next = changes.last().map_or(after, |c| c.seq);
    Ok(Some(ChangePage {
        stream_id,
        head,
        next,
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
