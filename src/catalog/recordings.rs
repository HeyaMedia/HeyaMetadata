//! Candidate versions within the same credited artist. Keep each store's IDs.
use super::{discography::track_name, model::Recording};
use heya_metadata_api::RecordingMatch;
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

pub(super) fn codes(input: &[String]) -> BTreeSet<String> {
    input
        .iter()
        .map(|s| s.replace('-', "").to_ascii_uppercase())
        .filter(|s| {
            s.len() == 12
                && s.bytes().take(2).all(|c| c.is_ascii_alphabetic())
                && s.bytes().skip(2).take(3).all(|c| c.is_ascii_alphanumeric())
                && s.bytes().skip(5).all(|c| c.is_ascii_digit())
        })
        .collect()
}
fn compare(a: &str, b: &str, first: &Recording, other: &Recording) -> Option<(bool, i64)> {
    let (left, right) = (first.duration_ms?, other.duration_ms?);
    if left <= 0 || right <= 0 || left.abs_diff(right) > 2500 {
        return None;
    }
    let (x, y) = (codes(&first.isrcs), codes(&other.isrcs));
    let shared = !x.is_disjoint(&y);
    if !shared && !x.is_empty() && !y.is_empty() {
        return None;
    }
    let title = track_name(a);
    if !shared && (title.is_empty() || title != track_name(b)) {
        return None;
    }
    Some((shared, right))
}

type Song = (
    i32,
    String,
    Option<i32>,
    Option<Vec<String>>,
    Option<String>,
);

/// The provider that a song is known from.
macro_rules! source {
    () => {
        "CASE WHEN EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)
           THEN 'musicbrainz' ELSE (SELECT x.provider FROM external_ids x
           WHERE x.item_id=i.id ORDER BY x.provider LIMIT 1) END"
    };
}

pub async fn matches(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Vec<RecordingMatch>>> {
    let first: Option<Song> = sqlx::query_as(concat!(
        "SELECT i.id,i.title,s.length_ms,s.isrcs,",
        source!(),
        " FROM items i JOIN songs s ON s.item_id=i.id WHERE i.uuid=$1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((song, title, length, isrcs, source)) = first else {
        return Ok(None);
    };
    let Some(length) = length else {
        return Ok(Some(Vec::new()));
    };
    let first = Recording {
        duration_ms: Some(i64::from(length)),
        isrcs: isrcs.unwrap_or_default(),
        ..Default::default()
    };
    // Only songs that the same artist is first credited on can match. A
    // featured guest alone must not join two unrelated recordings.
    let rows: Vec<(Uuid, String, i32, Option<Vec<String>>, Option<String>)> =
        sqlx::query_as(concat!(
            "SELECT i.uuid,i.title,s.length_ms,s.isrcs,",
            source!(),
            " FROM songs own
             JOIN LATERAL (SELECT artist_id FROM artist_credit_names
               WHERE artist_credit_id=own.artist_credit_id ORDER BY position LIMIT 1) a ON true
             JOIN artist_credit_names n ON n.artist_id=a.artist_id
             JOIN songs s ON s.artist_credit_id=n.artist_credit_id AND s.item_id<>own.item_id
               AND s.length_ms BETWEEN $2-2500 AND $2+2500
             JOIN items i ON i.id=s.item_id
             WHERE own.item_id=$1 AND NOT EXISTS (SELECT FROM artist_credit_names o
               WHERE o.artist_credit_id=n.artist_credit_id AND o.position<n.position)
             LIMIT 1000"
        ))
        .bind(song)
        .bind(length)
        .fetch_all(pool)
        .await?;
    let mut hits = Vec::new();
    for (other_id, other_title, other_length, other_isrcs, other_source) in rows {
        let other = Recording {
            duration_ms: Some(i64::from(other_length)),
            isrcs: other_isrcs.unwrap_or_default(),
            ..Default::default()
        };
        let Some((shared_isrc, duration_ms)) = compare(&title, &other_title, &first, &other) else {
            continue;
        };
        let Some(provider) = other_source else {
            continue;
        };
        if source.as_ref() == Some(&provider) {
            continue;
        }
        hits.push(RecordingMatch {
            id: other_id,
            title: other_title,
            provider,
            duration_ms,
            shared_isrc,
            confidence: if shared_isrc { 98 } else { 80 },
        });
    }
    hits.sort_by_key(|r| (std::cmp::Reverse(r.confidence), r.id));
    hits.truncate(20);
    Ok(Some(hits))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_conflicts_and_noisy_durations() {
        let mut a = Recording {
            duration_ms: Some(230000),
            isrcs: vec!["JP-PO0-22-01806".into()],
            ..Default::default()
        };
        let mut b = Recording {
            duration_ms: Some(231000),
            ..Default::default()
        };
        assert_eq!(
            compare("New Genesis", "New Genesis (feat. Ado)", &a, &b),
            Some((false, 231000))
        );
        assert!(compare("New Genesis", "New Genesis (Live)", &a, &b).is_none());
        b.isrcs.push("JPPO02201806".into());
        assert_eq!(
            compare("新時代", "New Genesis", &a, &b),
            Some((true, 231000))
        );
        b.isrcs = vec!["JPPO02201807".into()];
        assert!(compare("Same", "Same", &a, &b).is_none());
        a.duration_ms = Some(9000);
        b.isrcs.clear();
        assert!(compare("Same", "Same", &a, &b).is_none());
    }

    #[test]
    fn romanized_and_respelled_titles_need_close_durations() {
        let a = Recording {
            duration_ms: Some(180000),
            ..Default::default()
        };
        let b = Recording {
            duration_ms: Some(181000),
            ..Default::default()
        };
        for (left, right) in [
            ("네모네모", "NEMONEMO"),
            ("Love & Hate", "Love and Hate"),
            ("Café", "Cafe (feat. Guest)"),
        ] {
            assert_eq!(compare(left, right, &a, &b), Some((false, 181000)));
        }
        // A symbol-only name may be a placeholder for an unknown title.
        assert!(compare("?", "?", &a, &b).is_none());
        assert!(compare("네모네모", "NEMONEMO (Remix)", &a, &b).is_none());
        let far = Recording {
            duration_ms: Some(190000),
            ..Default::default()
        };
        assert!(compare("네모네모", "NEMONEMO", &a, &far).is_none());
    }
}
