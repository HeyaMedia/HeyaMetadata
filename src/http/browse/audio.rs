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
    let ids: Option<(String, String)> = sqlx::query_as(
        "SELECT a.value,t.value FROM items p
         JOIN items s ON s.uuid=$2 AND s.kind='song'
         JOIN external_ids a ON a.item_id=p.id AND a.provider='deezer'
         JOIN external_ids t ON t.item_id=s.id AND t.provider='deezer'
         WHERE p.uuid=$1 AND p.kind='release'
           AND EXISTS(SELECT FROM tracks x WHERE x.release_id=p.id AND x.song_id=s.id)
         LIMIT 1",
    )
    .bind(parent)
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let (album, id) = ids
        .filter(|(a, t)| catalog::lookup::positive(a) && catalog::lookup::positive(t))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    Ok(Track { album, id })
}

/// The preview address of one track in Deezer's answer about its album.
fn clip(body: &[u8], track: &str) -> Option<String> {
    let data: serde_json::Value = serde_json::from_slice(body).ok()?;
    data["tracks"]["data"]
        .as_array()?
        .iter()
        .find(|row| row["id"].as_u64().is_some_and(|id| id.to_string() == track))?["preview"]
        .as_str()
        .filter(|url| movies::clips::allowed(url))
        .map(str::to_owned)
}

async fn read(pool: &PgPool, track: &Track) -> Result<Json<Clip>, ApiError> {
    // The addresses are signed and expire, so only a fresh answer serves.
    let found: Option<(i32, String, bool)> = sqlx::query_as(
        "SELECT id,state,coalesce(checked_at>now()-interval '5 minutes',false) FROM sources
         WHERE provider='deezer' AND section='album_preview' AND key=$1",
    )
    .bind(&track.album)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(match found {
        Some((_, s, _)) if s == "running" || s == "waiting" => state("pending"),
        Some((source, s, true)) if s == "ready" => {
            let mut conn = pool.acquire().await.map_err(ApiError::unavailable)?;
            let body = crate::sources::body(&mut conn, source)
                .await
                .map_err(ApiError::unavailable)?;
            match body.and_then(|body| clip(&body, &track.id)) {
                Some(url) => Json(Clip {
                    state: "ready",
                    url: Some(url),
                }),
                None => state("missing"),
            }
        }
        Some((_, s, _)) if s == "failed" => state("failed"),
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
