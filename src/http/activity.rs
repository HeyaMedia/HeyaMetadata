//! Provider work only. Never return River arguments, IDs of clients,
//! search text, fingerprints, external identifiers or raw error messages.
use super::{ApiError, browse};
use axum::{Extension, Json, extract::State, http::HeaderMap};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json as DbJson};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) struct LocalCatalogue(pub bool);

#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Activity {
    jobs: Vec<Job>,
    throughput: Throughput,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Job {
    provider: String,
    kind: String,
    state: String,
    /// Available only on the local catalogue listener with a loopback Host.
    entity_id: Option<Uuid>,
    title: Option<String>,
    at: String,
    duration_ms: Option<i64>,
    error: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Throughput {
    completed_5m: i64,
    failed_5m: i64,
    completed_1h: i64,
}

pub(super) async fn recent(
    State(pool): State<PgPool>,
    Extension(local): Extension<LocalCatalogue>,
    headers: HeaderMap,
) -> Result<Json<Activity>, ApiError> {
    let details = local.0 && browse::local_host(&headers).is_some();
    let DbJson(result): DbJson<Activity> = sqlx::query_scalar(include_str!("activity.sql"))
        .bind(details)
        .fetch_one(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(result))
}
