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
    /// Each artist by itself: a song of two is on the channel of one.
    names: Vec<String>,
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
    // The song must be on the release, or credited to the artist.
    sqlx::query_as(
        "SELECT coalesce(t.title,i.title) AS title,
            coalesce((SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)
                      FROM artist_credit_names n
                      WHERE n.artist_credit_id=coalesce(t.artist_credit_id,s.artist_credit_id)),
                     CASE WHEN p.kind='artist' THEN p.title END,'') AS artist,
            nullif(coalesce(t.length_ms,s.length_ms),-1)::bigint AS duration_ms,
            ARRAY(SELECT n.name FROM artist_credit_names n
              WHERE n.artist_credit_id=coalesce(t.artist_credit_id,s.artist_credit_id)
              ORDER BY n.position) AS names,
            ARRAY(SELECT split_part(split_part(w.url,'/channel/',2),'/',1) FROM websites w
              WHERE w.item_id=ANY(ARRAY(SELECT n.artist_id FROM artist_credit_names n
                     WHERE n.artist_credit_id=coalesce(t.artist_credit_id,s.artist_credit_id)))
                AND w.url ~ '^https://(www[.]|music[.])?youtube[.]com/channel/[a-zA-Z0-9_-]+/?$')
              AS channels
         FROM items p
         JOIN items i ON i.uuid=$2 AND i.kind='song'
         JOIN songs s ON s.item_id=i.id
         LEFT JOIN LATERAL (SELECT title,artist_credit_id,length_ms,true AS found FROM tracks
             WHERE p.kind='release' AND release_id=p.id AND song_id=i.id
             ORDER BY disc_id,part,position LIMIT 1) t ON true
         WHERE p.uuid=$1 AND (t.found OR p.kind='artist' AND EXISTS(
             SELECT FROM artist_credit_names n
             WHERE n.artist_credit_id=s.artist_credit_id AND n.artist_id=p.id))",
    )
    .bind(parent)
    .bind(id)
    .fetch_optional(pool)
    .await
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

/// The names of a song: the whole title, and its Japanese, Chinese or Korean
/// half alone when the other half only says the same in English.
fn forms(title: &str) -> Vec<&str> {
    let eastern = |s: &str| {
        s.chars()
            .filter(|c| matches!(*c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}'))
            .count()
    };
    let mut all = vec![title];
    for (between, end) in [(" - ", ""), (" / ", ""), (" (", ")"), ("（", "）")] {
        let Some((first, second)) = title.split_once(between) else {
            continue;
        };
        let Some(second) = second.strip_suffix(end) else {
            continue;
        };
        for (own, other) in [(first, second), (second, first)] {
            let translated = other.is_ascii() && !named_version(other);
            if eastern(own) >= 2 && translated {
                all.push(own.trim());
            }
        }
    }
    all
}

/// A half that names another version is no translation.
fn named_version(text: &str) -> bool {
    let words = text.to_lowercase();
    words.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "ver"
                | "version"
                | "mix"
                | "remix"
                | "live"
                | "instrumental"
                | "acoustic"
                | "edit"
                | "cover"
                | "karaoke"
                | "feat"
                | "ft"
                | "remaster"
                | "remastered"
                | "demo"
                | "inst"
                | "tv"
                | "size"
                | "short"
                | "piano"
                | "english"
                | "japanese"
        )
    })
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
            self.artist,
            forms(&self.title).last()?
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
        let candidate = name_key(title);
        if artist.is_empty() {
            return None;
        }
        let (form, wanted) = forms(&self.title)
            .into_iter()
            .map(|form| (form, name_key(form)))
            .find(|(_, key)| !key.is_empty() && candidate.contains(key))?;
        let channel_key = name_key(channel);
        let artists = || std::iter::once(&self.artist).chain(&self.names);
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
        .any(|s| {
            artists()
                .map(|name| name_key(name))
                .any(|name| !name.is_empty() && channel_key.strip_prefix(&name) == Some(*s))
        });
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
            && !(explicit
                && artists().any(|name| phrase(title, name))
                && diff.is_some_and(|d| d <= 8))
        {
            return None;
        }
        if !exact && !phrase(title, form) {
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
    fn a_translated_title_counts_by_its_own_half() {
        assert_eq!(forms("海の歌 - Song of the Sea").last(), Some(&"海の歌"));
        assert_eq!(forms("Song of the Sea (海の歌)").last(), Some(&"海の歌"));
        for whole in [
            "海の歌 (piano ver.)",
            "Low - High",
            "海の歌",
            "海の歌 - Live",
        ] {
            assert_eq!(forms(whole), [whole]);
        }
    }
    #[test]
    fn studio_songs_require_the_right_artist_version_and_playable_duration() {
        let song = Song {
            title: "Show".into(),
            artist: "Ado".into(),
            duration_ms: Some(192000),
            names: vec!["Ado".into(), "Second Name".into()],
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
        other["snippet"] =
            json!({"title":"Show", "channelTitle":"Second Name - Topic", "channelId":"x"});
        assert!(song.score(&other).is_some());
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
