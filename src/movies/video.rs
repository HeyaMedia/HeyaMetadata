//! An interactive video lookup is anchored to a saved track. The browser
//! cannot supply search terms, arbitrary video IDs, or the upstream URL.
use super::{SourceKey, provider::Outcome};
use crate::catalog::lookup::name_key;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Song {
    pub title: String,
    pub artist: String,
    duration_ms: Option<i64>,
    channels: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Video {
    pub video: String,
    pub title: String,
    pub channel: String,
}

pub(crate) fn valid_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub(crate) fn key(parent: Uuid, id: Uuid) -> SourceKey {
    SourceKey::new("youtube", "track_video", &format!("{parent}/{id}"), "und")
}

pub(crate) async fn lookup(pool: &PgPool, key: &SourceKey) -> sqlx::Result<Option<Song>> {
    let Some((parent, id)) = key.external.split_once('/') else {
        return Ok(None);
    };
    let (Ok(parent), Ok(id)) = (Uuid::parse_str(parent), Uuid::parse_str(id)) else {
        return Ok(None);
    };
    let mut ids = vec![parent];
    if crate::archive::catalog_enabled() {
        let artists: Vec<Uuid> = sqlx::query_scalar(
            "SELECT d.target FROM dependency d JOIN entity e ON e.id=d.target
           WHERE d.source=$1 AND e.kind='artist'",
        )
        .bind(parent)
        .fetch_all(pool)
        .await?;
        ids.extend(artists);
    }
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    sqlx::query_as(
        "SELECT t->>'title' AS title,
            coalesce(nullif(t#>>'{credits,0,name}',''),a->>'title',CASE WHEN e.kind='artist' THEN p.body->>'title' END,'') AS artist,
            (t->>'duration_ms')::bigint AS duration_ms,
            ARRAY(SELECT split_part(split_part(url->>'title','/channel/',2),'/',1)
              FROM projection artist, jsonb_array_elements(artist.links) url
              WHERE artist.entity_id=CASE WHEN e.kind='artist' THEN e.id ELSE (a->>'entity_id')::uuid END
                AND url->>'relation'='url' AND url->>'title' ~ '^https://(www[.]|music[.])?youtube[.]com/channel/[a-zA-Z0-9_-]+/?$') AS channels
         FROM projection p JOIN entity e ON p.entity_id=e.id AND NOT e.retired
         JOIN entity song ON song.id=$2 AND song.kind='recording' AND NOT song.retired
         CROSS JOIN LATERAL jsonb_array_elements(p.links) WITH ORDINALITY AS rows(t,n)
         LEFT JOIN LATERAL (SELECT c AS a FROM jsonb_array_elements(p.links) WITH ORDINALITY credit(c,pos)
             WHERE c->>'relation'='artist_credit' ORDER BY pos LIMIT 1) artist ON true
         WHERE p.entity_id=$1 AND p.language='und' AND t->>'entity_id'=$2::text
           AND ((e.kind='release' AND t->>'relation' IN ('track','store_track'))
             OR (e.kind='artist' AND t->>'relation'='top_track'))
         ORDER BY n LIMIT 1"
    ).bind(parent).bind(id).fetch_optional(&mut *tx).await
}

fn seconds(value: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut start = 0;
    let s = value.strip_prefix("PT")?;
    for (i, c) in s.char_indices() {
        if c.is_ascii_digit() {
            continue;
        }
        let factor = match c {
            'H' => 3600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
        total = total.checked_add(s[start..i].parse::<u64>().ok()?.checked_mul(factor)?)?;
        start = i + 1;
    }
    (start == s.len() && total > 0).then_some(total)
}

// Do not match short names within a different word ("Show" / "Showtime").
// Whole CJK titles can be delimited by fullwidth punctuation or brackets.
fn phrase(text: &str, expected: &str) -> bool {
    let words = |v: &str| {
        v.split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let needle = words(expected);
    !needle.is_empty() && words(text).windows(needle.len()).any(|w| w == needle)
}

impl Song {
    pub fn query(&self) -> Option<String> {
        if self.artist.trim().is_empty()
            || self.title.trim().is_empty()
            || self.artist.len() + self.title.len() > 360
        {
            return None;
        }
        Some(format!(
            "{} {} official music video",
            self.artist, self.title
        ))
    }
    fn score(&self, v: &Value) -> Option<(u8, Video)> {
        let video = v["id"].as_str()?;
        let snippet = &v["snippet"];
        let title = snippet["title"].as_str()?;
        let channel = snippet["channelTitle"].as_str()?;
        if !valid_id(video)
            || v["status"]["embeddable"] != true
            || v["status"]["privacyStatus"] != "public"
            || snippet["liveBroadcastContent"]
                .as_str()
                .is_some_and(|s| s != "none")
            || v["contentDetails"]["contentRating"]["ytRating"] == "ytAgeRestricted"
        {
            return None;
        }
        let length = seconds(v["contentDetails"]["duration"].as_str()?)?;
        let diff = self
            .duration_ms
            .filter(|m| *m > 0)
            .map(|m| length.abs_diff(m as u64 / 1000));
        if diff.is_some_and(|d| d > 45) || (diff.is_none() && !(45..=1200).contains(&length)) {
            return None;
        }
        let artist = name_key(&self.artist);
        let wanted = name_key(&self.title);
        let candidate = name_key(title);
        if artist.is_empty() || wanted.is_empty() || !candidate.contains(&wanted) {
            return None;
        }
        let channel_key = name_key(channel);
        let trusted = self.channels.iter().any(|id| snippet["channelId"] == *id);
        let artist_channel = [
            "",
            "official",
            "topic",
            "vevo",
            "officialchannel",
            "officialyoutubechannel",
        ]
        .iter()
        .any(|s| channel_key.strip_prefix(&artist) == Some(*s));
        let words = title.to_lowercase();
        let other_version = [
            "cover",
            "remix",
            "live",
            "karaoke",
            "teaser",
            "short",
            "shorts",
            "reaction",
            "lyrics",
            "instrumental",
            "tutorial",
            "slowed",
            "sped",
            "nightcore",
            "acoustic",
            "trailer",
            "edit",
            "ファンメイド",
            "歌ってみた",
        ];
        let original = self.title.to_lowercase();
        if other_version.iter().any(|&word| {
            !original.contains(word)
                && (words
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|s| s == word)
                    || (!word.is_ascii() && words.contains(word)))
        }) {
            return None;
        }
        let explicit = phrase(title, "official") || phrase(title, "music video");
        let stripped = candidate.strip_prefix(&artist).unwrap_or(&candidate);
        let exact = stripped == wanted || candidate == wanted;
        if !trusted
            && !artist_channel
            && !(explicit && phrase(title, &self.artist) && diff.is_some_and(|d| d <= 8))
        {
            return None;
        }
        if !exact && !phrase(title, &self.title) {
            return None;
        }
        let score = if trusted {
            50
        } else if artist_channel {
            40
        } else {
            10
        } + u8::from(exact) * 12
            + u8::from(explicit) * 5
            + u8::from(diff.is_some_and(|d| d <= 4)) * 15;
        Some((
            score,
            Video {
                video: video.into(),
                title: title.into(),
                channel: channel.into(),
            },
        ))
    }

    pub(super) fn parse(&self, body: &[u8], candidates: Option<&str>) -> Outcome {
        let Ok(data) = serde_json::from_slice::<Value>(body) else {
            return Outcome::invalid("video search answer is not JSON");
        };
        let Some(items) = data["items"].as_array() else {
            return Outcome::invalid("video search answer has no items");
        };
        let Some(ids) = candidates else {
            let ids = items
                .iter()
                .filter_map(|v| v["id"]["videoId"].as_str())
                .filter(|s| valid_id(s))
                .take(8)
                .collect::<Vec<_>>();
            return if ids.is_empty() {
                Outcome::Missing
            } else {
                Outcome::Continue(Some(ids.join(",")))
            };
        };
        items
            .iter()
            .filter(|v| ids.split(',').any(|id| v["id"] == id))
            .filter_map(|v| self.score(v))
            .max_by_key(|(score, _)| *score)
            .map_or(Outcome::Missing, |(_, video)| Outcome::Video(video))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn studio_songs_require_the_right_artist_version_and_playable_duration() {
        let song = Song {
            title: "Show".into(),
            artist: "Ado".into(),
            duration_ms: Some(192000),
            channels: vec!["trusted".into()],
        };
        let verified = json!({"id":"abcdefghij0","status":{"embeddable":true,"privacyStatus":"public"},
            "snippet":{"title":"【Ado】Show","channelTitle":"Ado","channelId":"trusted"},
            "contentDetails":{"duration":"PT3M12S"}});
        assert!(song.score(&verified).is_some());
        for title in [
            "【Ado】Showtime",
            "Show (LIVE)",
            "Show - karaoke",
            "Show Remix",
            "Another song",
            "Show 歌ってみた",
        ] {
            let mut item = verified.clone();
            item["snippet"]["title"] = json!(title);
            assert!(song.score(&item).is_none(), "{title}");
        }
        let mut other = verified.clone();
        other["snippet"] = json!({"title":"Show", "channelTitle":"Other", "channelId":"unknown"});
        assert!(song.score(&other).is_none());
        for (key, field, value) in [
            ("status", "embeddable", json!(false)),
            ("status", "privacyStatus", json!("private")),
            ("contentDetails", "duration", json!("PT30S")),
            ("contentDetails", "duration", json!("PT1H30M12S")),
            ("snippet", "liveBroadcastContent", json!("live")),
        ] {
            let mut item = verified.clone();
            item[key][field] = value;
            assert!(song.score(&item).is_none());
        }
    }
}
