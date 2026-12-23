//! The official videos of one artist, from the MusicBrainz mirror.
use super::{ApiError, PgPool, Uuid, saved};
use crate::musicbrainz::Mirror;
use heya_metadata_api::ArtistVideos;

/// Videos of one artist, or None without a saved artist record.
pub(in crate::http) async fn read(
    pool: &PgPool,
    id: Uuid,
) -> Result<Option<ArtistVideos>, ApiError> {
    let Some(center) = saved(pool, id).await?.filter(|c| c.kind == "artist") else {
        return Ok(None);
    };
    let mut videos = Vec::new();
    if let Some(artist) = center.mbid {
        let mirror = Mirror::published(pool)
            .await
            .map_err(ApiError::unavailable)?;
        if let Some(mirror) = mirror.filter(|m| m.has("recording")) {
            videos = mirror.videos(artist).await.map_err(ApiError::unavailable)?;
        }
    }
    Ok(Some(ArtistVideos {
        artist_id: id,
        videos,
    }))
}
