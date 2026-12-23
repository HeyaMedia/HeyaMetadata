use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;

use super::ApiError;

#[derive(Serialize, JsonSchema)]
pub struct Health {
    status: &'static str,
}

pub async fn live() -> Json<Health> {
    Json(Health { status: "live" })
}

pub async fn ready(State(pool): State<PgPool>) -> Result<Json<Health>, ApiError> {
    crate::db::ready(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    if crate::archive::catalog_enabled() && !crate::catalog::served::ON {
        crate::archive::ClickHouse::connect()
            .map_err(ApiError::unavailable)?
            .execute("SELECT entity_id FROM heya_catalog LIMIT 0", vec![])
            .await
            .map_err(ApiError::unavailable)?;
    }
    Ok(Json(Health { status: "ready" }))
}
