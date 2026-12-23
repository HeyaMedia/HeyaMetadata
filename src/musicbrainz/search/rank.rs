//! Artists by name and by the date of their latest release, which the writer
//! keeps in `artists.latest_release`.
use super::Mirror;
use anyhow::Result;
use sqlx::AssertSqlSafe;
use uuid::Uuid;

/// An artist that only MusicBrainz knows, for the catalogue's list.
pub(crate) struct Ranked {
    pub mbid: Uuid,
    pub title: String,
    pub latest: String,
}

/// How many artists have a record. Counting millions on every page is too
/// slow, so one count serves until the next update.
async fn artists(mirror: &Mirror) -> Result<i64> {
    static COUNT: tokio::sync::Mutex<Option<(u64, i64)>> = tokio::sync::Mutex::const_new(None);
    let mut held = COUNT.lock().await;
    if let Some((version, count)) = *held
        && version == mirror.version
    {
        return Ok(count);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artists a JOIN musicbrainz_records m ON m.item_id=a.item_id",
    )
    .fetch_one(&mirror.pool)
    .await?;
    *held = Some((mirror.version, count));
    Ok(count)
}

impl Mirror {
    /// The dates of chosen artists.
    pub(crate) async fn latest(&self, artists: &[Uuid]) -> Result<Vec<(Uuid, String)>> {
        Ok(sqlx::query_as(
            "SELECT i.uuid,a.latest_release FROM items i JOIN artists a ON a.item_id=i.id
             WHERE i.uuid=ANY($1) AND a.latest_release IS NOT NULL",
        )
        .bind(artists)
        .fetch_all(&self.pool)
        .await?)
    }

    /// A page of the artists that are not among `saved`, in the order of the
    /// catalogue, and how many of those there are.
    pub(crate) async fn ranked(
        &self,
        sort: &str,
        saved: &[Uuid],
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Ranked>)> {
        let order = match sort {
            "newest" => "a.latest_release DESC NULLS LAST,a.item_id",
            "oldest" => "a.latest_release,a.item_id",
            _ => "fold(i.sort_title),i.id",
        };
        let sql = format!(
            "SELECT i.uuid,i.title,coalesce(a.latest_release,'')
             FROM artists a JOIN items i ON i.id=a.item_id
             WHERE i.kind='artist' AND NOT i.uuid=ANY($1)
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
             ORDER BY {order} LIMIT $2 OFFSET $3"
        );
        let rows: Vec<(Uuid, String, String)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(saved)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;
        let rows = rows
            .into_iter()
            .map(|(mbid, title, latest)| Ranked {
                mbid,
                title,
                latest,
            })
            .collect();
        let saved = i64::try_from(saved.len())?;
        Ok(((artists(self).await? - saved).max(0), rows))
    }
}
