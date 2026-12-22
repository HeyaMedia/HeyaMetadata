//! The official videos of an artist: MusicBrainz video recordings that link
//! to YouTube.
use super::columnar::Mirror;
use anyhow::Result;
use heya_metadata_api::MusicVideo;
use serde::Deserialize;
use std::collections::HashSet;
use uuid::Uuid;

/// Video recordings read for one artist.
const RECORDINGS: usize = 2000;
/// Videos returned for one artist.
const VIDEOS: usize = 48;

impl Mirror {
    pub(crate) async fn videos(&self, artist: Uuid) -> Result<Vec<MusicVideo>> {
        #[derive(Deserialize)]
        struct Found {
            mbid: Uuid,
        }
        // Any version, so the newest one is checked again below.
        let found: Vec<Found> = self
            .rows(&format!(
                "SELECT DISTINCT mbid FROM heya_mb_item
                 WHERE kind='recording' AND has(credits,toUUID('{artist}')) AND video
                   AND batch IN ({}) ORDER BY mbid LIMIT {RECORDINGS}",
                self.batches
            ))
            .await?;
        let found: Vec<Uuid> = found.into_iter().map(|row| row.mbid).collect();
        let mut items = self.items("recording", &found).await?;
        let artist = artist.to_string();
        let credited = |row: &serde_json::Value| {
            row["credits"]
                .as_array()
                .and_then(|all| all.iter().position(|id| id.as_str() == Some(&artist)))
        };
        items.retain(|_, row| row["video"].as_bool() == Some(true) && credited(row).is_some());
        let links = self.relations("recording", &items).await?;
        let mut videos: Vec<MusicVideo> = Vec::new();
        for (recording, links) in links {
            let Some(row) = items.get(&recording) else {
                continue;
            };
            let title = row["title"].as_str().unwrap_or_default();
            videos.extend(
                links
                    .iter()
                    .filter(|link| link["ended"].as_bool() != Some(true))
                    .filter_map(|link| youtube(link["url"]["resource"].as_str()?))
                    .map(|youtube| MusicVideo {
                        youtube,
                        title: title.into(),
                        recording,
                        featured: credited(row) != Some(0),
                    }),
            );
        }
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
