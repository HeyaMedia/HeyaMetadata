//! `mb.artist_rank`: every artist with the date of its latest release, for
//! release-date paging. Refreshed once a day.
use super::Mirror;
use anyhow::Result;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

/// A release edition counts for the credits of its group.
const REFRESH: &str = "
INSERT INTO mb.artist_rank AS r (artist,cover_group,mbid,latest,name)
WITH editions AS (
    SELECT album_group AS id,max(date COLLATE \"C\") AS date FROM mb.release
    WHERE date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$' AND date COLLATE \"C\" <= CURRENT_DATE::text
    GROUP BY album_group
), groups AS (
    SELECT i.id,i.credit,greatest(
        CASE WHEN d.date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$' AND d.date COLLATE \"C\" <= CURRENT_DATE::text
             THEN d.date COLLATE \"C\" END, e.date) AS date
    FROM mb.item i
    LEFT JOIN mb.release_group d ON d.id=i.id
    LEFT JOIN editions e ON e.id=i.id
    WHERE i.kind=9 AND i.sequence IS NOT NULL
), dated AS (
    SELECT DISTINCT ON (c.artist) c.artist,g.date,g.id
    FROM groups g JOIN mb.credit_artist c ON c.credit=g.credit
    WHERE g.date IS NOT NULL ORDER BY c.artist,g.date DESC,g.id DESC
)
SELECT a.id,d.id,a.mbid,coalesce(d.date,''),lower(a.title)
FROM mb.item a LEFT JOIN dated d ON d.artist=a.id
WHERE a.kind=2 AND a.sequence IS NOT NULL
ON CONFLICT (artist) DO UPDATE SET cover_group=excluded.cover_group,mbid=excluded.mbid,
    latest=excluded.latest,name=excluded.name
WHERE (r.cover_group,r.mbid,r.latest,r.name)
    IS DISTINCT FROM (excluded.cover_group,excluded.mbid,excluded.latest,excluded.name)";

/// Bring the ranking up to date, unless another server is doing so. With
/// `stale_only`, only when it is from an earlier day.
pub(in crate::musicbrainz) async fn refresh(pool: &PgPool, stale_only: bool) -> Result<()> {
    let mut tx = pool.begin().await?;
    let leader: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(18293431,9)")
        .fetch_one(&mut *tx)
        .await?;
    let fresh: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mb.artist_rank_state WHERE built::date=CURRENT_DATE)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !leader || stale_only && fresh {
        return Ok(());
    }
    sqlx::raw_sql("SET LOCAL work_mem='256MB'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(REFRESH).execute(&mut *tx).await?;
    sqlx::query(
        "DELETE FROM mb.artist_rank r WHERE NOT EXISTS
         (SELECT 1 FROM mb.item i WHERE i.id=r.artist AND i.sequence IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM mb.artist_rank_state")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO mb.artist_rank_state(built,total) SELECT now(),count(*) FROM mb.artist_rank",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// An artist that only MusicBrainz knows, for the catalogue's list.
pub(crate) struct Ranked {
    pub mbid: Uuid,
    pub title: String,
    pub latest: String,
}

impl Mirror {
    /// The dates of chosen artists.
    pub(crate) async fn latest(&self, artists: &[Uuid]) -> Result<Vec<(Uuid, String)>> {
        Ok(sqlx::query_as(
            "SELECT mbid,latest FROM mb.artist_rank WHERE mbid=ANY($1) AND latest<>''",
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
            "newest" => "latest DESC,mbid DESC",
            "oldest" => "(latest=''),latest,mbid",
            _ => "name,mbid",
        };
        let sql = format!(
            "SELECT a.mbid,i.title,a.latest FROM (
                 SELECT artist,mbid,latest,name FROM mb.artist_rank
                 WHERE NOT mbid=ANY($1) ORDER BY {order} LIMIT $2 OFFSET $3) a
             JOIN mb.item i ON i.id=a.artist ORDER BY {order}"
        );
        let rows = async {
            sqlx::query_as::<_, (Uuid, String, String)>(AssertSqlSafe(sql))
                .bind(saved)
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await
        };
        let total = async {
            sqlx::query_scalar::<_, i64>(
                "SELECT coalesce((SELECT total FROM mb.artist_rank_state),0)
                    - (SELECT count(*) FROM mb.artist_rank WHERE mbid=ANY($1))",
            )
            .bind(saved)
            .fetch_one(&self.pool)
            .await
        };
        let (rows, total) = tokio::try_join!(rows, total)?;
        let rows = rows
            .into_iter()
            .map(|(mbid, title, latest)| Ranked {
                mbid,
                title,
                latest,
            })
            .collect();
        Ok((total, rows))
    }
}

// The day's releases join the ranking here, and so do the day's updates.
pub(crate) async fn maintain(
    pool: PgPool,
    stop: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(300));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=stop.cancelled()=>return Ok(()),
            _=timer.tick()=>{}
        }
        let run = async {
            if Mirror::published(&pool)
                .await?
                .is_some_and(|m| m.has("artist"))
            {
                refresh(&pool, true).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            _=stop.cancelled()=>return Ok(()),
            result=run=>if let Err(error)=result {
                tracing::warn!(%error, "could not prepare the music catalogue");
            }
        }
    }
}
