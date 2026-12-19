//! Candidate versions within the same credited artist. Keep each store's IDs.
use super::{discography::track_name, model::*};
use heya_metadata_api::RecordingMatch;
use sqlx::{PgPool, types::Json};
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

pub async fn matches(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Vec<RecordingMatch>>> {
    let Some(item) = super::read(pool, id, "en-US").await? else {
        return Ok(None);
    };
    let Detail::Recording(first) = &item.record.detail else {
        return Ok(None);
    };
    // Use the reverse dependency index for the primary credited artist. A
    // featured guest alone must not join two unrelated recordings.
    let mut ids = vec![id];
    if crate::archive::catalog_enabled() {
        // Only recordings that credit the same artist can match. Exclude
        // unrelated albums and every other relation on the artist's page.
        let candidates: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT d.source FROM dependency own
             JOIN entity artist ON artist.id=own.target AND artist.kind='artist'
             JOIN dependency d ON d.target=artist.id AND d.source<>$1
             JOIN entity e ON e.id=d.source AND e.kind='recording' AND NOT e.retired
             WHERE own.source=$1",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        ids.extend(candidates);
    }
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    let rows: Vec<Json<Record>>=sqlx::query_scalar(
        "WITH artist AS (
           SELECT (l->>'entity_id')::uuid AS id FROM projection p, jsonb_array_elements(p.links) WITH ORDINALITY AS a(l,pos)
           WHERE p.entity_id=$1 AND l->>'relation'='artist_credit' AND l->>'entity_id' IS NOT NULL
           ORDER BY p.language,pos LIMIT 1
        )
        SELECT DISTINCT ON (p.entity_id) p.body FROM artist a JOIN dependency d ON d.target=a.id
         JOIN entity e ON e.id=d.source AND e.kind='recording' AND NOT e.retired AND e.id<>$1
         JOIN projection p ON p.entity_id=e.id
         WHERE (SELECT l->>'entity_id' FROM jsonb_array_elements(p.links) WITH ORDINALITY AS a(l,pos)
                 WHERE l->>'relation'='artist_credit' AND l->>'entity_id' IS NOT NULL ORDER BY pos LIMIT 1)=a.id::text
         ORDER BY p.entity_id,p.language LIMIT 1000")
        .bind(id).fetch_all(&mut *tx).await?;
    drop(tx);
    let mut hits = Vec::new();
    for Json(row) in rows {
        let Detail::Recording(other) = &row.detail else {
            continue;
        };
        let Some((shared_isrc, duration_ms)) =
            compare(&item.record.title, &row.title, first, other)
        else {
            continue;
        };
        let Some(source) = row.evidence.get("title") else {
            continue;
        };
        if item
            .record
            .evidence
            .get("title")
            .is_some_and(|s| s.source == source.source)
        {
            continue;
        }
        hits.push(RecordingMatch {
            id: row.id,
            title: row.title,
            provider: source.source.clone(),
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
