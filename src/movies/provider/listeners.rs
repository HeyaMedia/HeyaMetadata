//! How many people listen to each of the artists that share a name, as
//! ListenBrainz counts them. Last.fm keeps one page per name, which describes
//! the best known of them; these numbers are there to tell which one that is.

use super::Provider;
use crate::movies::worker::{rest, turn};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Last.fm artist pages looked at in one step.
const PAGE: i64 = 500;
/// The most that ListenBrainz answers in one request.
const ASKED: usize = 1000;
const STEP: Duration = Duration::from_secs(30);
/// ListenBrainz's row in `providers`, which holds its gap, pause and rest.
const GATE: &str = "listenbrainz";
/// Steps to wait after the last page, before the first is looked at again.
const REST: u32 = 120;

#[derive(Deserialize)]
struct Counted {
    artist_mbid: Uuid,
    total_user_count: Option<i64>,
    total_listen_count: Option<i64>,
}

impl Provider {
    /// Keep the numbers of shared names up to date until `stop`.
    pub(crate) async fn keep_listeners(self, pool: PgPool, stop: CancellationToken) {
        let mut tick = tokio::time::interval(STEP);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (mut after, mut rest) = (String::new(), 0);
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = tick.tick() => {}
            }
            if rest > 0 {
                rest -= 1;
                continue;
            }
            match self.listeners(&pool, &after).await {
                Ok(next) => {
                    if next.is_none() {
                        rest = REST;
                    }
                    after = next.unwrap_or_default();
                }
                Err(error) => tracing::warn!("could not ask for listener numbers: {error:#}"),
            }
        }
    }

    /// Ask for what is due among the names on the page of Last.fm artists that
    /// starts behind the key `after`. The answer is the key that the next page
    /// starts behind, or none after the last page.
    async fn listeners(&self, pool: &PgPool, after: &str) -> Result<Option<String>> {
        // A number is good for 90 days. A name of one artist needs none.
        let (next, due): (Option<String>, Vec<Uuid>) = sqlx::query_as(
            "WITH page AS MATERIALIZED (
                 SELECT key,item_id FROM sources
                 WHERE provider='lastfm' AND section='artist' AND key>$1
                 ORDER BY key LIMIT $2
             ), named AS (
                 SELECT DISTINCT fold(i.title) AS name
                 FROM page p JOIN items i ON i.id=p.item_id AND i.kind='artist'
             ), shared AS (
                 SELECT i.id,i.uuid,count(*) OVER (PARTITION BY n.name) AS bearers
                 FROM named n JOIN items i ON i.kind='artist' AND fold(i.title)=n.name
                 JOIN musicbrainz_records m ON m.item_id=i.id
             )
             SELECT (SELECT max(key) FROM page), ARRAY(
                 SELECT s.uuid FROM shared s WHERE s.bearers>1 AND NOT EXISTS (
                     SELECT FROM artist_listeners l WHERE l.artist_id=s.id
                         AND l.checked_at>now()-interval '90 days'))",
        )
        .bind(after)
        .bind(PAGE)
        .fetch_one(pool)
        .await?;
        for asked in due.chunks(ASKED) {
            // Closed: this page is looked at again in a later step.
            if !turn(pool, GATE, STEP).await? {
                return Ok(Some(after.to_owned()));
            }
            let response = self
                .client
                .post(format!(
                    "{}/1/popularity/artist",
                    self.base("api.listenbrainz.org")
                ))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .timeout(Duration::from_secs(30))
                .body(serde_json::to_vec(
                    &serde_json::json!({ "artist_mbids": asked }),
                )?)
                .send()
                .await?;
            let status = response.status();
            if matches!(status.as_u16(), 401 | 403 | 429 | 503) {
                let after_header = response.headers().get(reqwest::header::RETRY_AFTER);
                let (seconds, reason) = match status.as_u16() {
                    401 | 403 => (300, "requests_refused"),
                    _ => (super::retry_after(after_header), "rate_limited"),
                };
                rest(pool, GATE, seconds, reason, false).await?;
                tracing::warn!(%status, seconds, "ListenBrainz wants no requests now");
                return Ok(Some(after.to_owned()));
            }
            ensure!(status.is_success(), "ListenBrainz answered {status}");
            let counted: Vec<Counted> = serde_json::from_slice(&response.bytes().await?)
                .context("ListenBrainz sent another form of answer")?;
            // An artist that it does not know is kept too, so it is not asked
            // for again at once.
            sqlx::query(
                "INSERT INTO artist_listeners(artist_id,listeners,listens,checked_at)
                 SELECT i.id,c.listeners,c.listens,now()
                 FROM unnest($1::uuid[],$2::bigint[],$3::bigint[]) c(uuid,listeners,listens)
                 JOIN items i ON i.uuid=c.uuid AND i.kind='artist'
                 ON CONFLICT(artist_id) DO UPDATE SET listeners=excluded.listeners,
                     listens=excluded.listens,checked_at=excluded.checked_at",
            )
            .bind(counted.iter().map(|c| c.artist_mbid).collect::<Vec<_>>())
            .bind(
                counted
                    .iter()
                    .map(|c| c.total_user_count)
                    .collect::<Vec<_>>(),
            )
            .bind(
                counted
                    .iter()
                    .map(|c| c.total_listen_count)
                    .collect::<Vec<_>>(),
            )
            .execute(pool)
            .await?;
        }
        if !due.is_empty() {
            tracing::info!(artists = due.len(), "asked for listener numbers");
        }
        Ok(next)
    }
}
