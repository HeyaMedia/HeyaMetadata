//! Compressed Chromaprint input only. Audio and API keys do not enter jobs.
use super::{
    candidates::Choice,
    flows,
    lookup::{self, Decision},
    model::Claims,
    music::mbid,
    screen::{list, text},
};
use crate::movies::{self, SourceKey};
pub use heya_metadata_api::FingerprintInput as Input;
use heya_metadata_api::{FingerprintRecording, FingerprintReleaseGroup};
use riverqueue::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

pub async fn discover(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    input: &Input,
    retry: bool,
) -> anyhow::Result<Decision> {
    let Some(key) = source(actor, input) else {
        return Ok(Decision::state("invalid"));
    };
    // A caller without an account keeps no lookup, so it sees no candidates.
    if actor.is_nil() || retry {
        let result = movies::admit(pool, jobs, actor, &key, None, retry, Some(input)).await?;
        return lookup::decision(pool, &key, result).await;
    }
    let found = flows::identify(pool, jobs, actor, key, input.clone()).await?;
    lookup::answer(pool, found).await
}

pub(super) fn source(actor: Uuid, input: &Input) -> Option<SourceKey> {
    if !(1..=86400).contains(&input.duration)
        || !(16..=65536).contains(&input.fingerprint.len())
        || !input
            .fingerprint
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let digest = Sha256::new()
        .chain_update(actor.as_bytes())
        .chain_update(input.duration.to_be_bytes())
        .chain_update(input.fingerprint.as_bytes())
        .finalize();
    Some(SourceKey::new(
        "acoustid",
        "search_recording",
        &hex::encode(digest),
        "und",
    ))
}

const MAX_ARTISTS: usize = 8;
const MAX_RELEASE_GROUPS: usize = 20;
const MAX_TEXT: usize = 500;

fn short(v: &Value) -> Option<String> {
    text(v).map(|s| s.chars().take(MAX_TEXT).collect())
}

fn release_groups(v: &Value) -> Vec<FingerprintReleaseGroup> {
    let mut groups: Vec<_> = list(v)
        .iter()
        .filter_map(|g| {
            Some(FingerprintReleaseGroup {
                id: text(&g["id"]).and_then(|s| mbid(&s))?.parse().ok()?,
                title: short(&g["title"])?,
                primary_type: short(&g["type"]),
                secondary_types: list(&g["secondarytypes"])
                    .iter()
                    .filter_map(short)
                    .take(8)
                    .collect(),
            })
        })
        .collect();
    // The cap must not drop a studio album in favor of compilations.
    groups.sort_by_key(|g| {
        let rank = match g.primary_type.as_deref() {
            _ if !g.secondary_types.is_empty() => 2,
            Some("Album") => 0,
            Some("EP" | "Single") => 1,
            _ => 2,
        };
        (rank, g.id)
    });
    groups.dedup_by_key(|g| g.id);
    groups.truncate(MAX_RELEASE_GROUPS);
    groups
}

pub fn parse(v: &Value) -> Option<Vec<Choice>> {
    if v["status"] != "ok" {
        return None;
    }
    let mut ranked = Vec::new();
    for result in v["results"].as_array()? {
        let Some(score) = result["score"].as_f64().filter(|n| (0.0..=1.0).contains(n)) else {
            continue;
        };
        for r in list(&result["recordings"]) {
            let Some(id) = text(&r["id"]).and_then(|s| mbid(&s)) else {
                continue;
            };
            let Some(title) = short(&r["title"]) else {
                continue;
            };
            let recording = FingerprintRecording {
                score,
                duration_ms: r["duration"]
                    .as_f64()
                    .filter(|s| *s > 0.0 && *s <= 86400.0)
                    .map(|s| (s * 1000.0).round() as i64),
                title,
                artists: list(&r["artists"])
                    .iter()
                    .filter_map(|a| short(&a["name"]))
                    .take(MAX_ARTISTS)
                    .collect(),
                release_groups: release_groups(&r["releasegroups"]),
            };
            ranked.push((score, id, recording));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = BTreeSet::new();
    Some(
        ranked
            .into_iter()
            .filter(|(_, id, _)| seen.insert(id.clone()))
            .take(20)
            .map(|(_, id, recording)| Choice {
                kind: "recording".into(),
                ids: Claims::from([("musicbrainz".into(), id)]),
                title: if recording.artists.is_empty() {
                    recording.title.clone()
                } else {
                    format!("{} — {}", recording.artists.join(", "), recording.title)
                },
                date: None,
                recording: Some(recording),
                artist: None,
                duration_ms: None,
                store: None,
                barcode: None,
                bind: false,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(n: usize) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    fn evidence(choice: &Choice) -> &FingerprintRecording {
        choice.recording.as_ref().unwrap()
    }

    #[test]
    fn recordings_of_one_song_keep_their_own_length_and_albums() {
        let choices = parse(&json!({"status":"ok","results":[
            {"score":0.5,"recordings":[{"id":id(1),"title":"Song","duration":180}]},
            {"score":0.98,"recordings":[
                {"id":id(2),"title":"Song","duration":217.4,"artists":[{"name":"A"},{"name":"B"}],
                 "releasegroups":[
                    {"id":id(12),"title":"Hits","type":"Album","secondarytypes":["Compilation"]},
                    {"id":id(11),"title":"Song","type":"Single"},
                    {"id":id(13),"title":"Debut","type":"Album"},
                    {"id":id(13),"title":"Debut","type":"Album"},
                    {"id":"bad","title":"Skipped"},
                    {"id":id(14)}]},
                {"id":id(1),"title":"Song","duration":181}
            ]}
        ]}))
        .unwrap();
        assert_eq!(choices.len(), 2);
        // The better score wins for a recording listed twice.
        let first = evidence(&choices[0]);
        assert_eq!((first.score, first.duration_ms), (0.98, Some(181_000)));
        assert!(first.artists.is_empty() && first.release_groups.is_empty());
        assert_eq!(choices[0].title, "Song");
        let second = evidence(&choices[1]);
        assert_eq!(choices[1].title, "A, B — Song");
        assert_eq!(second.duration_ms, Some(217_400));
        assert_eq!(second.artists, ["A", "B"]);
        assert_eq!(
            second
                .release_groups
                .iter()
                .map(|g| g.title.as_str())
                .collect::<Vec<_>>(),
            ["Debut", "Song", "Hits"]
        );
        assert_eq!(second.release_groups[2].secondary_types, ["Compilation"]);
    }

    #[test]
    fn missing_fields_are_absent_and_lists_are_bounded() {
        let groups: Vec<_> = (0..30)
            .map(|n| json!({"id":id(100 + n),"title":"Compilation"}))
            .chain([json!({"id":id(999),"title":"Studio","type":"Album"})])
            .collect();
        let artists: Vec<_> = (0..12).map(|_| json!({"name":"x".repeat(900)})).collect();
        let mut recordings = vec![
            json!({"id":id(0),"title":"Full","duration":-1,"artists":artists,"releasegroups":groups}),
            json!({"id":id(1)}),
            json!({"title":"No ID"}),
        ];
        recordings.extend((2..40).map(|n| json!({"id":id(n),"title":"Song"})));
        let choices = parse(&json!({"status":"ok","results":[
            {"recordings":[{"id":id(50),"title":"No score"}]},
            {"score":1,"recordings":recordings},
            {"score":0.4}
        ]}))
        .unwrap();
        assert_eq!(choices.len(), 20);
        let full = evidence(&choices[0]);
        assert_eq!(full.duration_ms, None);
        assert_eq!(full.artists.len(), MAX_ARTISTS);
        assert_eq!(full.artists[0].len(), MAX_TEXT);
        assert_eq!(full.release_groups.len(), MAX_RELEASE_GROUPS);
        assert_eq!(full.release_groups[0].title, "Studio");
        let bare = serde_json::to_value(evidence(&choices[1])).unwrap();
        assert_eq!(
            bare,
            json!({"score":1.0,"title":"Song","artists":[],"release_groups":[]})
        );
        assert!(parse(&json!({"status":"error"})).is_none());
        assert_eq!(
            parse(&json!({"status":"ok","results":[]})).unwrap().len(),
            0
        );
    }

    #[test]
    fn a_choice_saved_without_evidence_still_reads() {
        let old =
            json!({"kind":"recording","ids":{"musicbrainz":id(1)},"title":"A — Song","date":null});
        let choice: Choice = serde_json::from_value(old.clone()).unwrap();
        assert!(choice.recording.is_none());
        assert_eq!(serde_json::to_value(choice).unwrap(), old);
    }
}
