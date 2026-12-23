//! Provider work only. Never return River arguments, IDs of clients,
//! search text, fingerprints, external identifiers or raw error messages.
use super::{ApiError, browse};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Activity {
    jobs: Vec<Job>,
    throughput: Throughput,
}

#[derive(Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
struct Job {
    provider: String,
    kind: String,
    state: String,
    /// Available only to the operator, at the server itself.
    entity_id: Option<Uuid>,
    title: Option<String>,
    at: String,
    duration_ms: Option<i64>,
    error: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
struct Throughput {
    completed_5m: i64,
    failed_5m: i64,
    completed_1h: i64,
}

pub(super) async fn recent(State(pool): State<PgPool>) -> Result<Json<Activity>, ApiError> {
    // Activity is public. Records and their titles are for the operator only.
    let jobs = sqlx::query_as(include_str!("activity.sql"))
        .bind(browse::operator())
        .fetch_all(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let throughput = sqlx::query_as(
        "SELECT
            count(*) FILTER(WHERE state<>'failed' AND checked_at>=now()-interval '5 minutes') AS completed_5m,
            count(*) FILTER(WHERE state='failed' AND checked_at>=now()-interval '5 minutes') AS failed_5m,
            count(*) FILTER(WHERE state<>'failed') AS completed_1h
         FROM sources WHERE checked_at>=now()-interval '1 hour'",
    )
    .fetch_one(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(Json(Activity { jobs, throughput }))
}
