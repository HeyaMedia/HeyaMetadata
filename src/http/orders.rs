//! Viewing orders of franchises, all in one answer.
use super::{
    ApiError,
    shared::{self, Actor},
};
use crate::catalog::viewing_orders;
use aide::axum::{ApiRouter, routing::get_with};
use axum::{Json, extract::State, http::HeaderMap, response::Response};
use heya_metadata_api::ViewingOrders;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/viewing-orders",
        get_with(all, |op| {
            shared::authenticated("Catalog", op)
                .id("viewingOrders")
                .summary("Read the viewing orders of franchises")
                .description("Every collection with its viewing orders, such as release order and story order. The first order of a collection is the default. Send the ETag of the last answer in If-None-Match to get 304 while nothing changed.")
                .response::<200, Json<ViewingOrders>>()
        }),
    )
}

async fn all(
    _: Actor,
    State(pool): State<PgPool>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let answer = viewing_orders::all(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let body = serde_json::to_vec(&answer).map_err(ApiError::unavailable)?;
    let tag = format!("\"{}\"", hex::encode(Sha256::digest(&body)));
    shared::conditional(headers, tag, answer, true)
}
