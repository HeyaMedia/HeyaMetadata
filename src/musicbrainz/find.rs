//! Releases by barcode and by the ID of a disc.
use super::pg::Mirror;
use anyhow::Result;
use serde_json::Value;
use uuid::Uuid;

impl Mirror {
    /// Records as a search names them, in the order asked for.
    async fn hits(&self, path: &str, wanted: &[Uuid]) -> Result<Vec<Value>> {
        let items = self.items(path, wanted).await?;
        let album = matches!(path, "release-group" | "release");
        Ok(wanted
            .iter()
            .filter_map(|id| items.get(id))
            .map(|row| {
                let mut hit = super::record::summary(path, row);
                if !album {
                    hit["name"] = row["title"].clone();
                }
                hit
            })
            .collect())
    }

    /// The releases with a barcode.
    #[allow(dead_code)] // For the matcher.
    pub(crate) async fn by_barcode(&self, barcode: &str) -> Result<Vec<Value>> {
        let wanted: Vec<Uuid> = sqlx::query_scalar(
            "SELECT i.uuid FROM releases r JOIN items i ON i.id=r.item_id
             WHERE r.barcode=$1
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
             ORDER BY i.uuid LIMIT 100",
        )
        .bind(barcode)
        .fetch_all(&self.pool)
        .await?;
        self.hits("release", &wanted).await
    }

    /// The releases with a disc of this ID.
    #[allow(dead_code)] // For the matcher.
    pub(crate) async fn by_disc_id(&self, code: &str) -> Result<Vec<Value>> {
        let wanted: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT i.uuid FROM disc_ids d JOIN discs m ON m.id=d.disc_id
             JOIN items i ON i.id=m.release_id
             WHERE d.code=$1
               AND EXISTS (SELECT 1 FROM musicbrainz_records r WHERE r.item_id=i.id)
             ORDER BY i.uuid LIMIT 100",
        )
        .bind(code)
        .fetch_all(&self.pool)
        .await?;
        self.hits("release", &wanted).await
    }
}
