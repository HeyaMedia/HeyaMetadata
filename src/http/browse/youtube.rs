//! Catalogue-only search and polling. Candidate IDs stay in the worker.
use super::*;
use crate::catalog::model::{Link, Reference};
use crate::movies::{self, Admission, SourceKey, video};
use axum::Json;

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
    let result: Option<(String, Option<String>, bool, Option<String>, Option<String>)> =
        sqlx::query_as(
            "SELECT s.state,s.error,coalesce(s.checked_at>now()-interval '14 days',false),
               v.key,v.title
             FROM sources s
             LEFT JOIN videos v ON v.item_id=s.item_id AND v.site='youtube' AND v.provider='youtube'
             WHERE s.provider='youtube' AND s.section='track_video' AND s.key=$1",
        )
        .bind(&key.external)
        .fetch_optional(pool)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(match result {
        Some((_, Some(reason), ..))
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
        Some((s, ..)) if s == "waiting" || s == "running" => state("pending"),
        Some((s, _, true, Some(id), title)) if s == "ready" && video::valid_id(&id) => {
            Json(Match {
                state: "ready",
                video: Some(video::Video {
                    video: id,
                    title: title.unwrap_or_default(),
                    channel: String::new(),
                }),
            })
        }
        Some((s, ..)) if s == "failed" => state("failed"),
        _ => state("missing"),
    })
}

pub(super) async fn request(
    State(pool): State<PgPool>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Match>, ApiError> {
    let key = checked(&pool, parent, id).await?;
    Ok(
        match movies::admit(
            &pool,
            crate::movies::Ticket::Internal,
            &key,
            Some(id),
            false,
        )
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

// Artist pages list the videos already found for their songs.
pub(super) async fn artist_matches(pool: &PgPool, id: Uuid) -> Result<Vec<Link>, ApiError> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT v.key,v.title FROM (
           SELECT s.item_id FROM items a
           JOIN artist_credit_names n ON n.artist_id=a.id
           JOIN songs s ON s.artist_credit_id=n.artist_credit_id
           WHERE a.uuid=$1 LIMIT 5000) own
         JOIN videos v ON v.item_id=own.item_id AND v.site='youtube' AND v.provider='youtube'
         LIMIT 100",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let mut links = rows
        .into_iter()
        .filter(|(key, _)| video::valid_id(key))
        .map(|(key, title)| Link {
            relation: "video".into(),
            title: title.unwrap_or_default(),
            source: Some("youtube".into()),
            target: Some(Reference {
                kind: "video".into(),
                scheme: "youtube".into(),
                value: key,
            }),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    links.sort_by(|a, b| a.title.cmp(&b.title));
    links.dedup_by(|a, b| a.title == b.title);
    Ok(links)
}
