//! A playback click can request one album's previews. Resolve both Deezer IDs
//! from a live parent/recording link on every request, including polls.
use super::*;
use crate::movies::{self, Admission, SourceKey};
use axum::{Extension, Json};

struct Track {
    album: String,
    id: String,
}

#[derive(serde::Serialize)]
pub(super) struct Clip {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

fn state(state: &'static str) -> Json<Clip> {
    Json(Clip { state, url: None })
}

async fn resolve(pool: &PgPool, parent: Uuid, id: Uuid) -> Result<Track, ApiError> {
    let mut tx = crate::archive::catalog::scope(pool, &[parent])
        .await
        .map_err(ApiError::unavailable)?;
    let ids: Option<(String, String)> = sqlx::query_as(
        "SELECT a.value,t.value FROM projection p
         JOIN entity album ON album.id=p.entity_id AND NOT album.retired AND album.kind='release'
         JOIN claim a ON a.entity_id=p.entity_id AND a.scheme='deezer' AND a.kind='release'
         JOIN entity song ON song.id=$2 AND NOT song.retired AND song.kind='recording'
         JOIN claim t ON t.entity_id=song.id AND t.scheme='deezer' AND t.kind='recording'
         WHERE p.entity_id=$1 AND p.language='und' AND EXISTS (
             SELECT FROM jsonb_array_elements(p.links) l WHERE l->>'relation'='store_track'
             AND l->>'source'='deezer' AND l->>'entity_id'=$2::text
             AND l#>>'{target,scheme}'='deezer' AND l#>>'{target,kind}'='recording'
             AND l#>>'{target,value}'=t.value)",
    )
    .bind(parent)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    drop(tx);
    let (album, id) = ids
        .filter(|(a, t)| catalog::lookup::positive(a) && catalog::lookup::positive(t))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    Ok(Track { album, id })
}

async fn read(pool: &PgPool, track: &Track) -> Result<Json<Clip>, ApiError> {
    let result:Option<(String,Option<String>)> = sqlx::query_as(
        "SELECT s.state,CASE WHEN s.state='ready' AND s.fresh_until>now() THEN p.clips->>$2::text END
         FROM source_record s LEFT JOIN deezer_preview p USING(generation)
         WHERE s.provider='deezer' AND s.kind='album_preview' AND s.external=$1 AND s.language='und'"
    ).bind(&track.album).bind(&track.id).fetch_optional(pool).await.map_err(ApiError::unavailable)?;
    Ok(match result {
        Some((s, _)) if s == "running" || s == "queued" => state("pending"),
        Some((s, Some(url))) if s == "ready" && movies::clips::allowed(&url) => Json(Clip {
            state: "ready",
            url: Some(url),
        }),
        Some((s, _)) if s == "failed" => state("failed"),
        _ => state("missing"),
    })
}

pub(super) async fn request(
    State(pool): State<PgPool>,
    Extension(jobs): Extension<riverqueue::Client>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Clip>, ApiError> {
    let track = resolve(&pool, parent, id).await?;
    let key = SourceKey::new("deezer", "album_preview", &track.album, "und");
    Ok(
        match movies::admit(&pool, &jobs, Uuid::nil(), &key, None, false, None)
            .await
            .map_err(ApiError::unavailable)?
        {
            Admission::Fresh => return read(&pool, &track).await,
            Admission::Pending(_) => state("pending"),
            Admission::Paused => state("paused"),
            Admission::Full => state("full"),
            Admission::Missing => state("missing"),
            Admission::Failed | Admission::NotFailed => state("failed"),
        },
    )
}

pub(super) async fn status(
    State(pool): State<PgPool>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Clip>, ApiError> {
    let track = resolve(&pool, parent, id).await?;
    read(&pool, &track).await
}
