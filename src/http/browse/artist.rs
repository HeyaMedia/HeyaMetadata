//! Browser addresses and passive progress for record metadata.
use super::*;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::{Json, response::Redirect};
use serde::Serialize;
use std::time::Duration;
use tokio::sync::Semaphore;

pub(super) fn redirect(id: Uuid, uri: &axum::http::Uri) -> Redirect {
    Redirect::temporary(&target(id, uri))
}

/// A merged record has moved for good, so search engines move with it.
pub(super) fn moved(id: Uuid, uri: &axum::http::Uri) -> Redirect {
    Redirect::permanent(&target(id, uri))
}

fn target(id: Uuid, uri: &axum::http::Uri) -> String {
    let mut href = format!("/catalog/{id}");
    if let Some(q) = uri.query() {
        href.push('?');
        href.push_str(q);
    }
    href
}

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

// The catalogue delivery is removed only after ClickHouse acknowledges
// publication. Never tell a browser to refresh before that point.
pub(super) async fn progress(pool: &PgPool, id: Uuid, lang: &str) -> Result<Progress, ApiError> {
    let (revision, delivery, states): (i64, bool, sqlx::types::Json<Vec<(String, String)>>) =
        sqlx::query_as(include_str!("artist_progress.sql"))
            .bind(id)
            .bind(lang)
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
    let pending = delivery
        || providers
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
    progress(&pool, id, view.requested_language()?)
        .await
        .map(Json)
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
    let lang = view.requested_language()?;
    let initial = progress(&pool, id, lang).await?;
    Ok(ws
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            let _ = tokio::time::timeout(
                Duration::from_secs(30),
                stream(socket, pool, id, lang, initial),
            )
            .await;
        }))
}

async fn stream(mut socket: WebSocket, pool: PgPool, id: Uuid, lang: &str, mut state: Progress) {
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
        let Ok(next) = progress(&pool, id, lang).await else {
            return;
        };
        state = next;
    }
}
