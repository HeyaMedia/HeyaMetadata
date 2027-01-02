//! LRCLIB v2 search returns metadata only. The media server owns lyrics text.
use super::{Canary, Manners, Proof, Read, Reader, Record, Request, Target};
use serde::{Deserialize, Serialize};

pub(super) struct Lrclib;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    id: u64,
    track_name: String,
    artist_name: String,
    album_name: String,
    duration: f64,
    instrumental: bool,
    has_plain_lyrics: bool,
    has_synced_lyrics: bool,
    has_word_sync: bool,
}

fn same(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && a.trim().to_lowercase() == b.trim().to_lowercase()
}

impl Reader for Lrclib {
    fn provider(&self) -> &'static str {
        "lrclib"
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 1100,
            jobs_a_day: Some(2500),
            keep_days: None,
            again_after_days: 30,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["song"]
    }

    fn secret(&self) -> Option<String> {
        Some(String::new())
    }

    fn keyed(&self) -> bool {
        false
    }

    fn ask(&self, target: &Target, _: Option<&str>, _: &str) -> Option<Request> {
        let [artist] = target.artists.as_slice() else {
            return None;
        };
        if target.section != "song"
            || target.length_ms.unwrap_or_default() <= 0
            || target.title.trim().is_empty()
            || artist.trim().is_empty()
        {
            return None;
        }
        Some(Request {
            host: "lrclib.net",
            path: "/api/v2/search".into(),
            query: vec![
                ("artist_name", artist.clone()),
                ("track_name", target.title.clone()),
            ],
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        let Ok(rows) = serde_json::from_slice::<Vec<Hit>>(body) else {
            return Read::Broken("expected LRCLIB search summaries".into());
        };
        let ([artist], Some(ms)) = (target.artists.as_slice(), target.length_ms) else {
            return Read::Missing;
        };
        // Never guess between two recordings with the same title. Keep all
        // version words and prefer a release actually credited to this song.
        let mut matches: Vec<_> = rows
            .iter()
            .filter(|r| {
                r.id > 0
                    && same(&target.title, &r.track_name)
                    && same(artist, &r.artist_name)
                    && r.duration > 0.0
                    && (r.duration * 1000.0 - f64::from(ms)).abs() <= 2000.0
                    && (r.instrumental
                        || r.has_plain_lyrics
                        || r.has_synced_lyrics
                        || r.has_word_sync)
            })
            .collect();
        if !target.albums.is_empty() {
            matches.retain(|r| target.albums.iter().any(|a| same(a, &r.album_name)));
        }
        let [hit] = matches.as_slice() else {
            return Read::Missing;
        };
        let mut record = Record::new(Proof::Name, hit.id.to_string(), hit.track_name.clone());
        record.has_lyrics = Some(!hit.instrumental);
        record.lyric_formats = Some([
            hit.instrumental,
            hit.has_plain_lyrics,
            hit.has_synced_lyrics,
            hit.has_word_sync,
        ]);
        Read::Record(Box::new(record))
    }

    fn kept(&self, body: &[u8]) -> Vec<u8> {
        // Also apply this allowlist to refused answers if the beta API changes.
        serde_json::from_slice::<Vec<Hit>>(body)
            .ok()
            .and_then(|hits| serde_json::to_vec(&hits).ok())
            .unwrap_or_default()
    }

    fn canaries(&self) -> Vec<Canary> {
        vec![]
    }
}

/// One indexed read for the whole batch. A definite new miss supersedes a
/// legacy match, but a failed refresh must not erase a known match.
pub(crate) async fn index(
    pool: &sqlx::PgPool,
    songs: &[i32],
) -> anyhow::Result<std::collections::HashMap<i32, crate::catalog::model::Lyrics>> {
    use crate::catalog::model::Lyrics;
    if songs.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<(i32, String, bool, bool, bool, Option<bool>)> = sqlx::query_as(
        "WITH wanted AS (
           SELECT i.id,i.uuid FROM items i WHERE i.id=ANY($1)
             AND EXISTS (SELECT FROM source_rules WHERE provider='lrclib' AND public)
         ), newer AS (
           SELECT w.id,s.state,r.external_id,f.instrumental,f.plain,f.synced,f.word_sync
           FROM wanted w JOIN sources s ON s.provider='lrclib' AND s.section='song' AND s.key=w.uuid::text
           LEFT JOIN source_records r ON r.source_id=s.id AND r.item_id=w.id
           LEFT JOIN source_lyric_formats f ON f.source_id=s.id
         )
         SELECT id,external_id,instrumental,plain,synced,word_sync FROM newer WHERE plain IS NOT NULL
         UNION ALL
         SELECT w.id,l.key,l.instrumental,l.plain_checksum IS NOT NULL,l.synced_checksum IS NOT NULL,NULL
         FROM wanted w JOIN lyrics l ON l.item_id=w.id AND l.provider='lrclib'
         WHERE NOT EXISTS (SELECT FROM newer n WHERE n.id=w.id AND (n.state='missing' OR n.plain IS NOT NULL))
           AND NOT EXISTS (SELECT FROM lyrics x WHERE x.item_id=w.id AND x.provider='lrclib' AND x.key<>l.key)",
    )
    .bind(songs)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(item, id, instrumental, has_plain, has_synced, has_word_sync)| {
                let lyrics = Lyrics {
                    id,
                    instrumental,
                    has_plain,
                    has_synced,
                    has_word_sync,
                    plain_sha256: None,
                    synced_sha256: None,
                };
                (item, lyrics)
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_matching_cut_can_supply_an_id() {
        let target = Target {
            section: "song".into(),
            title: "Harbor".into(),
            artists: vec!["The Boats".into()],
            albums: vec!["Pier".into()],
            length_ms: Some(213000),
            ..Default::default()
        };
        let row = serde_json::json!({"id":57,"trackName":"Harbor","artistName":"The Boats",
            "albumName":"Pier","duration":213.0,"instrumental":false,"hasPlainLyrics":true,
            "hasSyncedLyrics":true,"hasWordSync":false,"unexpected":"discard-me"});
        let ask = Lrclib.ask(&target, None, "").unwrap();
        assert_eq!(ask.path, "/api/v2/search");
        let read = |rows| Lrclib.read(&target, None, &serde_json::to_vec(&rows).unwrap());
        let rows = vec![row.clone()];
        let kept = Lrclib.kept(&serde_json::to_vec(&rows).unwrap());
        assert!(!String::from_utf8_lossy(&kept).contains("discard-me"));
        assert!(matches!(read(rows), Read::Record(r) if r.external_id == "57"));
        assert!(matches!(
            read(vec![row.clone(), row.clone()]),
            Read::Missing
        ));
        for (field, wrong) in [
            ("trackName", serde_json::json!("Harbor (Live)")),
            ("artistName", serde_json::json!("Other")),
            ("albumName", serde_json::json!("Remixes")),
            ("duration", serde_json::json!(210)),
        ] {
            let mut other = row.clone();
            other[field] = wrong;
            assert!(matches!(read(vec![other]), Read::Missing));
        }
    }
}
