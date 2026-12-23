//! Passive progress for every catalogue record.
use super::*;
use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use serde::Serialize;
use std::time::Duration;
use tokio::sync::Semaphore;

#[derive(Serialize, PartialEq)]
pub(super) struct Progress {
    pub revision: i64,
    pub pending: bool,
    providers: Vec<Provider>,
}

#[derive(Serialize, PartialEq)]
struct Provider {
    name: String,
    state: String,
}

/// Where the providers that were asked about a record are. A record can have
/// several requests for one provider; it is finished when all are.
const SNAPSHOT: &str = "
WITH item AS (SELECT id,(extract(epoch from changed_at)*1000000)::bigint AS revision
    FROM items WHERE uuid=$1),
  tasks AS (
    SELECT s.provider,CASE
        WHEN s.state='running' THEN 'fetching'
        WHEN s.state='waiting' AND (s.attempts>0 OR s.retry_at>now()) THEN 'retrying'
        ELSE s.state END AS state
    FROM item JOIN sources s ON s.item_id=item.id),
  providers AS (
    SELECT provider AS name,
      CASE WHEN bool_or(state='fetching') THEN 'fetching'
           WHEN bool_or(state='retrying') THEN 'retrying'
           WHEN bool_or(state='waiting') THEN 'waiting'
           WHEN bool_or(state='ready') AND bool_or(state='failed') THEN 'partial'
           WHEN bool_or(state='ready') THEN 'ready'
           WHEN bool_or(state='failed') THEN 'failed' ELSE 'missing' END AS state
    FROM tasks GROUP BY 1)
SELECT revision,
  coalesce((SELECT jsonb_agg(jsonb_build_array(name,state) ORDER BY name) FROM providers),
    '[]'::jsonb)
FROM item";

pub(super) async fn snapshot(pool: &PgPool, id: Uuid) -> Result<Progress, ApiError> {
    let (revision, states): (i64, sqlx::types::Json<Vec<(String, String)>>) =
        sqlx::query_as(SNAPSHOT)
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(ApiError::unavailable)?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "record_not_found"))?;
    let providers: Vec<_> = states
        .0
        .into_iter()
        .map(|(key, state)| Provider {
            name: ui::provider(&key).to_owned(),
            state,
        })
        .collect();
    let pending = providers
        .iter()
        .any(|p| matches!(p.state.as_str(), "fetching" | "retrying" | "waiting"));
    Ok(Progress {
        revision,
        pending,
        providers,
    })
}

pub(super) async fn status(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(view): Query<record::View>,
) -> Result<Json<Progress>, ApiError> {
    view.requested_language()?;
    snapshot(&pool, id).await.map(Json)
}

// This feed is read-only. A watcher neither schedules work nor keeps a
// database connection checked out between samples.
pub(super) async fn updates(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(view): Query<record::View>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    static WATCHERS: Semaphore = Semaphore::const_new(128);
    if !same_site(&headers) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "foreign_origin"));
    }
    let slot = WATCHERS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    view.requested_language()?;
    let initial = snapshot(&pool, id).await?;
    Ok(ws
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            let _ =
                tokio::time::timeout(Duration::from_secs(30), stream(socket, pool, id, initial))
                    .await;
        }))
}

async fn stream(mut socket: WebSocket, pool: PgPool, id: Uuid, mut state: Progress) {
    let mut previous = None;
    loop {
        if previous.as_ref() != Some(&state) {
            let Ok(body) = serde_json::to_string(&state) else {
                return;
            };
            if socket.send(Message::Text(body.into())).await.is_err() {
                return;
            }
            if !state.pending {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
        previous = Some(state);
        tokio::select! {
            _ = socket.recv() => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let Ok(next) = snapshot(&pool, id).await else {
            return;
        };
        state = next;
    }
}
