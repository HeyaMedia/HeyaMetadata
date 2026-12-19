//! Browser addresses and passive progress for artist metadata.
use super::*;
use axum::{Json, response::Redirect};
use serde::Serialize;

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

#[derive(Serialize)]
pub(super) struct Progress {
    revision: i64,
    pending: bool,
}

pub(super) async fn status(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Progress>, ApiError> {
    let (revision, pending): (i64, bool) = sqlx::query_as(
        "SELECT max(p.revision), EXISTS (SELECT FROM lookup_extra x WHERE x.entity_id=$1
           AND x.deadline>now() AND (x.generation IS NOT NULL OR x.due IS NOT NULL))
           OR EXISTS (SELECT FROM source_record WHERE entity_id=$1 AND state IN ('queued','running'))
         FROM projection p JOIN entity e ON p.entity_id=e.id
         WHERE e.id=$1 AND e.kind='artist' AND NOT e.retired HAVING count(*)>0"
    ).bind(id).fetch_optional(&pool).await.map_err(ApiError::unavailable)?
        .ok_or_else(||ApiError::new(StatusCode::NOT_FOUND, "artist_not_found"))?;
    Ok(Json(Progress { revision, pending }))
}
