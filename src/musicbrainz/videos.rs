//! The official videos of an artist: MusicBrainz video recordings that link
//! to YouTube.
use super::pg::Mirror;
use anyhow::Result;
use heya_metadata_api::MusicVideo;
use std::collections::HashSet;
use uuid::Uuid;

/// Video recordings read for one artist.
const RECORDINGS: i64 = 2000;
/// Videos returned for one artist.
const VIDEOS: usize = 48;

impl Mirror {
    pub(crate) async fn videos(&self, artist: Uuid) -> Result<Vec<MusicVideo>> {
        let rows: Vec<(Uuid, String, bool, String)> = sqlx::query_as(
            "SELECT s.uuid,s.title,s.position>0,w.url FROM (
                 SELECT i.id,i.uuid,i.title,min(c.position) AS position
                 FROM items a
                 JOIN artist_credit_names c ON c.artist_id=a.id
                 JOIN songs o ON o.artist_credit_id=c.artist_credit_id AND o.is_video
                 JOIN items i ON i.id=o.item_id
                 JOIN musicbrainz_records m ON m.item_id=i.id
                 WHERE a.uuid=$1 AND a.kind='artist'
                 GROUP BY i.id,i.uuid,i.title ORDER BY i.uuid LIMIT $2) s
             JOIN websites w ON w.item_id=s.id AND NOT w.ended
             ORDER BY s.uuid,w.type,w.url",
        )
        .bind(artist)
        .bind(RECORDINGS)
        .fetch_all(&self.pool)
        .await?;
        let mut videos: Vec<MusicVideo> = rows
            .into_iter()
            .filter_map(|(recording, title, featured, address)| {
                Some(MusicVideo {
                    youtube: youtube(&address)?,
                    title,
                    recording,
                    featured,
                })
            })
            .collect();
        videos.sort_by_cached_key(|v| (v.featured, v.title.to_lowercase(), v.youtube.clone()));
        // One video per YouTube ID and per title.
        let (mut ids, mut titles) = (HashSet::new(), HashSet::new());
        videos.retain(|v| ids.insert(v.youtube.clone()) && titles.insert(v.title.to_lowercase()));
        videos.truncate(VIDEOS);
        Ok(videos)
    }
}

fn youtube(address: &str) -> Option<String> {
    let url = reqwest::Url::parse(address).ok()?;
    let id = match url.host_str()? {
        "youtu.be" => url.path().trim_start_matches('/').to_owned(),
        "youtube.com" | "www.youtube.com" | "music.youtube.com" if url.path() == "/watch" => url
            .query_pairs()
            .find(|(key, _)| key == "v")?
            .1
            .into_owned(),
        _ => return None,
    };
    let valid = id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_youtube_videos_have_an_id() {
        assert_eq!(
            youtube("https://www.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            youtube("https://youtu.be/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(youtube("https://www.youtube.com/user/someone"), None);
        assert_eq!(youtube("https://vimeo.com/1234"), None);
    }
}
