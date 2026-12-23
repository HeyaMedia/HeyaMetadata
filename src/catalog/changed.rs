//! What an update of MusicBrainz means for the catalogue: the records that
//! have a row get it computed again, and a change of its digest raises the
//! revision and enters the feed. Everything else is dropped from `mb.changed`.

use anyhow::Result;
use serde_json::json;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::{compose::compose, served};

/// Entries taken in one transaction. The publication gate is held meanwhile,
/// so that no publication composes the same record from older data.
const BATCH: i64 = 100;

/// Work through everything an update has changed. A batch is removed from the
/// table only when its rows are written.
pub(crate) async fn changed(pool: &PgPool) -> Result<u64> {
    let mut published = 0;
    loop {
        let mut tx = pool.begin().await?;
        super::store::lock(&mut tx).await?;
        let taken: Vec<(String, Uuid)> = sqlx::query_as(
            "WITH taken AS (
                 DELETE FROM mb.changed WHERE (kind,mbid) IN
                     (SELECT kind,mbid FROM mb.changed ORDER BY kind,mbid LIMIT $1 FOR UPDATE)
                 RETURNING kind,mbid)
             SELECT replace(k.name,'-','_'),t.mbid FROM taken t JOIN mb.kind k ON k.id=t.kind",
        )
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        if taken.is_empty() {
            return Ok(published);
        }
        let wanted: Vec<_> = taken
            .iter()
            .map(|(kind, mbid)| json!({"kind": kind, "value": mbid}))
            .collect();
        let editions: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT p.entity_id,p.language FROM jsonb_to_recordset($1) AS r(kind text,value text)
             JOIN claim c ON c.kind=r.kind AND c.scheme='musicbrainz' AND c.value=r.value
             JOIN projection p ON p.entity_id=c.entity_id AND p.visible",
        )
        .bind(Json(wanted))
        .fetch_all(&mut *tx)
        .await?;
        if !editions.is_empty() {
            let mut ids: Vec<Uuid> = editions.iter().map(|e| e.0).collect();
            ids.sort_unstable();
            ids.dedup();
            let editions: std::collections::BTreeSet<_> = editions.into_iter().collect();
            let items: Vec<_> = compose(pool, &mut tx, &ids, None)
                .await?
                .into_iter()
                .filter(|i| editions.contains(&(i.record.id, i.record.language.clone())))
                .collect();
            let revised = served::store(&mut tx, &items, false).await?;
            let feed: Vec<_> = revised
                .iter()
                .map(|(id, language, revision)| {
                    json!({"entity_id": id, "language": language, "revision": revision})
                })
                .collect();
            sqlx::query(
                "INSERT INTO pending_change(entity_id,language,revision,action)
                 SELECT entity_id,language,revision,'upsert' FROM jsonb_to_recordset($1)
                     AS r(entity_id uuid,language text,revision bigint)",
            )
            .bind(Json(feed))
            .execute(&mut *tx)
            .await?;
            published += revised.len() as u64;
        }
        tx.commit().await?;
        tracing::info!(
            taken = taken.len(),
            published,
            "followed MusicBrainz changes"
        );
    }
}
