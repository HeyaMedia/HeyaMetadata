//! What changed, for media servers that keep copies. The feed advances in
//! commit order; a batch compares revisions, so that a missed event is found.
pub use heya_metadata_api::{Batch, BatchStatus, Change, ChangePage, Cursor, Known};
use sqlx::PgPool;
use uuid::Uuid;

/// The same number that a record carries as its revision.
macro_rules! revision {
    ($time:literal) => {
        concat!("(extract(epoch FROM ", $time, ")*1000000)::bigint")
    };
}

/// The changes after a cursor. None if the reader has missed some, or reads
/// another stream, and must reconcile.
pub async fn changes(pool: &PgPool, cursor: &Cursor) -> sqlx::Result<Option<ChangePage>> {
    // Boundaries and page in one snapshot: a cleanup must not move between.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .await?;
    let (stream, head, floor): (Uuid, i64, i64) =
        sqlx::query_as("SELECT uuid,last_change,oldest_change FROM service")
            .fetch_one(&mut *tx)
            .await?;
    let after = cursor.after.unwrap_or_default();
    // Only a new reader can start at the oldest change that is kept.
    let after = match cursor.stream_id {
        None if after == 0 => floor,
        Some(id) if id == stream && (floor..=head).contains(&after) => after,
        _ => return Ok(None),
    };
    let changes: Vec<Change> = sqlx::query_as(concat!(
        "SELECT c.id AS seq,c.item_uuid AS entity_id,'und' AS language,",
        revision!("coalesce(i.changed_at,c.changed_at)"),
        " AS revision,CASE c.action WHEN 'changed' THEN 'upsert' WHEN 'merged' THEN 'redirect'
             ELSE 'delete' END AS action,c.merged_into AS target
         FROM changes c LEFT JOIN items i ON i.uuid=c.item_uuid
         WHERE c.id>$1 ORDER BY c.id LIMIT $2"
    ))
    .bind(after)
    .bind(cursor.page_size())
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(ChangePage {
        stream_id: stream,
        head,
        next: changes.last().map_or(after, |c| c.seq),
        changes,
    }))
}

pub async fn batch(pool: &PgPool, lang: &str, items: &[Known]) -> sqlx::Result<Vec<BatchStatus>> {
    let ids: Vec<Uuid> = items.iter().map(|k| k.id).collect();
    let languages: Vec<Option<&str>> = items.iter().map(|k| k.language.as_deref()).collect();
    let revisions: Vec<Option<i64>> = items.iter().map(|k| k.revision).collect();
    sqlx::query_as(concat!(
        "SELECT k.id,
            CASE WHEN i.id IS NOT NULL THEN $4 END AS language,",
        revision!("i.changed_at"),
        " AS revision,g.merged_into AS target,
            CASE WHEN i.id IS NOT NULL THEN
                   CASE WHEN ",
        revision!("i.changed_at"),
        "=k.revision AND coalesce(k.language,$4)=$4 THEN 'unchanged' ELSE 'changed' END
                 WHEN g.action='merged' THEN 'redirect' WHEN g.action='removed' THEN 'deleted'
                 ELSE 'unknown' END AS state
         FROM unnest($1::uuid[],$2::text[],$3::bigint[]) WITH ORDINALITY k(id,language,revision,n)
         LEFT JOIN items i ON i.uuid=k.id
         LEFT JOIN LATERAL (SELECT action,merged_into FROM changes c
             WHERE c.item_uuid=k.id AND c.action<>'changed' AND i.id IS NULL
             ORDER BY c.id DESC LIMIT 1) g ON true
         ORDER BY k.n"
    ))
    .bind(ids)
    .bind(languages)
    .bind(revisions)
    .bind(lang)
    .fetch_all(pool)
    .await
}
