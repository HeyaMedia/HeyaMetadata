//! Catalogue-only search and polling. Candidate IDs stay in the worker.
use super::*;
use crate::catalog::model::{Link, Reference};
use crate::movies::{self, Admission, SourceKey, video};
use axum::{Extension, Json};

#[derive(serde::Serialize)]
pub(super) struct Match {
    state: &'static str,
    #[serde(flatten)]
    video: Option<video::Video>,
}

fn state(state: &'static str) -> Json<Match> {
    Json(Match { state, video: None })
}

async fn checked(pool: &PgPool, parent: Uuid, id: Uuid) -> Result<SourceKey, ApiError> {
    let key = video::key(parent, id);
    video::lookup(pool, &key)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    Ok(key)
}

async fn read(pool: &PgPool, key: &SourceKey) -> Result<Json<Match>, ApiError> {
    let result:Option<(String,Option<String>,Option<sqlx::types::Json<video::Video>>)>=sqlx::query_as(
        "SELECT state,error_code,CASE WHEN state='ready' AND fresh_until>now() THEN document END
         FROM source_record WHERE provider='youtube' AND kind='track_video' AND external=$1 AND language='und'"
    ).bind(&key.external).fetch_optional(pool).await.map_err(ApiError::unavailable)?;
    Ok(match result {
        Some((_, Some(reason), _))
            if matches!(
                reason.as_str(),
                "provider_quota"
                    | "quota_exhausted"
                    | "provider_disabled"
                    | "credentials_rejected"
                    | "rate_limited"
            ) =>
        {
            state("paused")
        }
        Some((s, _, _)) if s == "queued" || s == "running" => state("pending"),
        Some((_, _, Some(v))) if video::valid_id(&v.video) => Json(Match {
            state: "ready",
            video: Some(v.0),
        }),
        Some((s, _, _)) if s == "failed" => state("failed"),
        _ => state("missing"),
    })
}

pub(super) async fn request(
    State(pool): State<PgPool>,
    Extension(jobs): Extension<riverqueue::Client>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Match>, ApiError> {
    let key = checked(&pool, parent, id).await?;
    Ok(
        match movies::admit(&pool, &jobs, Uuid::nil(), &key, None, false, None)
            .await
            .map_err(ApiError::unavailable)?
        {
            Admission::Fresh | Admission::Failed => return read(&pool, &key).await,
            Admission::Pending(_) => state("pending"),
            Admission::Paused => state("paused"),
            Admission::Full => state("full"),
            Admission::Missing | Admission::NotFailed => state("missing"),
        },
    )
}

pub(super) async fn status(
    State(pool): State<PgPool>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Match>, ApiError> {
    let key = checked(&pool, parent, id).await?;
    read(&pool, &key).await
}

/// Read a current match for this verified recording without admitting any work.
pub(super) async fn cached(
    pool: &PgPool,
    parent: Uuid,
    id: Uuid,
) -> Result<Option<video::Video>, ApiError> {
    let key = video::key(parent, id);
    let Json(result) = read(pool, &key).await?;
    if result.video.is_some()
        && video::lookup(pool, &key)
            .await
            .map_err(ApiError::unavailable)?
            .is_some()
    {
        Ok(result.video)
    } else {
        Ok(None)
    }
}

// Artist pages reuse current, already-resolved matches. A cached match
// alone cannot establish that an album belongs to the requested artist.
pub(super) async fn artist_matches(pool: &PgPool, id: Uuid) -> Result<Vec<Link>, ApiError> {
    let parents: Vec<Uuid> = if crate::archive::catalog_enabled() {
        sqlx::query_scalar(
           "SELECT DISTINCT p.id FROM (SELECT $1::uuid AS id UNION ALL
                SELECT source FROM dependency d JOIN entity e ON d.source=e.id
                WHERE target=$1 AND e.kind='release' AND NOT e.retired) p
            JOIN source_record s ON p.id::text=split_part(s.external,'/',1)
            WHERE s.provider='youtube' AND s.kind='track_video' AND s.state='ready' AND s.fresh_until>now()")
            .bind(id).fetch_all(pool).await.map_err(ApiError::unavailable)?
    } else {
        Vec::new()
    };
    let mut tx = crate::archive::catalog::scope(pool, &parents)
        .await
        .map_err(ApiError::unavailable)?;
    let rows: Vec<sqlx::types::Json<video::Video>>=sqlx::query_scalar(
        "WITH parents AS (
            SELECT p.entity_id,p.links FROM projection p JOIN entity e ON p.entity_id=e.id
            WHERE NOT e.retired AND p.language='und' AND (e.id=$1 OR
              (e.kind='release' AND e.id IN (SELECT source FROM dependency WHERE target=$1)
               AND p.links @> jsonb_build_array(jsonb_build_object('relation','artist_credit','entity_id',$1::uuid))))
         )
         SELECT DISTINCT ON (s.document->>'video') s.document FROM source_record s
         JOIN parents p ON p.entity_id::text=split_part(s.external,'/',1)
         WHERE s.provider='youtube' AND s.kind='track_video' AND s.state='ready' AND s.fresh_until>now()
           AND EXISTS(SELECT FROM jsonb_array_elements(p.links) l WHERE l->>'relation' IN ('track','store_track','top_track')
             AND l->>'entity_id'=split_part(s.external,'/',2))
         ORDER BY s.document->>'video',s.checked_at DESC"
    ).bind(id).fetch_all(&mut *tx).await.map_err(ApiError::unavailable)?;
    drop(tx);
    let mut links = rows
        .into_iter()
        .map(|r| r.0)
        .filter(|v| video::valid_id(&v.video))
        .map(|v| Link {
            relation: "video".into(),
            title: v.title,
            role: Some(v.channel),
            source: Some("youtube".into()),
            target: Some(Reference {
                kind: "video".into(),
                scheme: "youtube".into(),
                value: v.video,
            }),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    links.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(links)
}
