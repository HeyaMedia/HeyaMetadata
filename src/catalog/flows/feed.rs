use super::Tx;
use heya_metadata_api::{Completion, CompletionPage, Cursor, LookupResult};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

pub(super) async fn advance(tx: &mut Tx<'_>, client: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO completion_stream(client_id,head) VALUES ($1,1)
        ON CONFLICT(client_id) DO UPDATE SET head=completion_stream.head+1 RETURNING head",
    )
    .bind(client)
    .fetch_one(&mut **tx)
    .await
}

pub async fn page(
    pool: &PgPool,
    client: Uuid,
    cursor: &Cursor,
) -> sqlx::Result<Option<CompletionPage>> {
    sqlx::query("INSERT INTO completion_stream(client_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(client)
        .execute(pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (stream_id, head, floor): (Uuid, i64, i64) =
        sqlx::query_as("SELECT id,head,floor FROM completion_stream WHERE client_id=$1")
            .bind(client)
            .fetch_one(&mut *tx)
            .await?;
    let after = cursor.after.unwrap_or_default();
    if cursor
        .stream_id
        .is_some_and(|s| s != stream_id || after < floor)
        || after > head
    {
        return Ok(None);
    }
    let start = after.max(floor);
    let rows: Vec<(i64, Json<LookupResult>)> = sqlx::query_as(
        "SELECT seq,outcome FROM lookup_request
         WHERE client_id=$1 AND seq>$2 ORDER BY seq LIMIT $3",
    )
    .bind(client)
    .bind(start)
    .bind(cursor.limit.unwrap_or(100))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let next = rows.last().map_or(start, |r| r.0);
    Ok(Some(CompletionPage {
        stream_id,
        head,
        next,
        completions: rows
            .into_iter()
            .map(|(seq, Json(result))| Completion { seq, result })
            .collect(),
    }))
}

pub async fn cleanup(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query("WITH expired AS (
        DELETE FROM lookup_request WHERE id IN (SELECT id FROM lookup_request
        WHERE finished_at<now()-interval '30 days' ORDER BY finished_at LIMIT 1000 FOR UPDATE SKIP LOCKED)
        RETURNING seq,client_id
      ), removed AS (SELECT client_id,max(seq) AS last FROM expired WHERE seq IS NOT NULL GROUP BY client_id)
      UPDATE completion_stream s SET floor=greatest(floor,removed.last) FROM removed WHERE removed.client_id=s.client_id")
      .execute(pool).await?;
    // Keep batches short even after prolonged downtime. The stream row
    // serializes the removal of a committed prefix with publication.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT floor FROM stream FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    sqlx::query("WITH prefix AS (
            SELECT seq,max(published_at) OVER (ORDER BY seq) AS newest FROM catalog_change
            ORDER BY seq LIMIT 1000
        ), removed AS (
            DELETE FROM catalog_change WHERE seq IN (SELECT seq FROM prefix WHERE newest<now()-interval '90 days')
            RETURNING seq
        ) UPDATE stream SET floor=(SELECT max(seq) FROM removed)
          WHERE EXISTS(SELECT FROM removed)").execute(&mut *tx).await?;
    tx.commit().await?;
    sqlx::query("WITH plans AS (
            DELETE FROM lookup_extra WHERE (entity_id,language,section) IN
            (SELECT entity_id,language,section FROM lookup_extra WHERE deadline<=now()
             ORDER BY deadline LIMIT 1000 FOR UPDATE SKIP LOCKED)
        ), old_receipts AS (
            DELETE FROM receipt WHERE id IN (SELECT id FROM receipt
            WHERE created_at<now()-interval '30 days' ORDER BY created_at LIMIT 1000 FOR UPDATE SKIP LOCKED)
        ), expired_queries AS (
            DELETE FROM source_record WHERE generation IN (SELECT generation FROM source_record
                WHERE (starts_with(kind,'search_') OR kind='artist_url') AND entity_id IS NULL
                  AND state IN ('ready','missing','failed') AND deadline<now()-interval '30 days'
                ORDER BY deadline LIMIT 500 FOR UPDATE SKIP LOCKED)
        ) DELETE FROM provider_charge WHERE (provider,bucket) IN
          (SELECT c.provider,c.bucket FROM provider_charge c JOIN provider_budget b USING(provider)
           WHERE c.bucket < CASE b.period WHEN 'rolling_day' THEN now()-interval '24 hours'
               ELSE date_trunc('month',now(),'UTC') END LIMIT 1000 FOR UPDATE OF c SKIP LOCKED)")
        .execute(pool).await?;
    Ok(())
}
