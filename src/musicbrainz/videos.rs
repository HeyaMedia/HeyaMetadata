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
        // A recording lists its addresses as the first end of the link.
        let rows: Vec<(Uuid, String, bool, String)> = sqlx::query_as(
            "SELECT s.mbid,s.title,s.position>0,u.address FROM (
                 SELECT s.id,s.mbid,s.title,min(c.position) AS position
                 FROM mb.item a
                 JOIN mb.credit_artist c ON c.artist=a.id
                 JOIN mb.item s ON s.credit=c.credit AND s.kind=7 AND s.sequence IS NOT NULL
                 JOIN mb.recording r ON r.id=s.id AND r.video
                 WHERE a.mbid=$1 AND a.kind=2
                 GROUP BY s.id,s.mbid,s.title ORDER BY s.mbid LIMIT $2) s
             JOIN mb.link l ON l.a=s.id AND l.ord_a IS NOT NULL
             JOIN mb.url u ON u.id=l.b
             LEFT JOIN mb.link_detail d ON d.link=l.id
             WHERE NOT coalesce(d.ended,false)
             ORDER BY s.mbid,l.ord_a",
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
