//! Compressed Chromaprint input only. Audio and API keys do not enter jobs.
use super::{
    candidates::{self, Choice},
    lookup::{self, Decision},
    model::Claims,
    music::mbid,
    screen::{list, text},
};
use crate::movies::{self, SourceKey};
pub use heya_metadata_api::FingerprintInput as Input;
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
    let result = movies::admit(pool, jobs, actor, &key, None, retry, Some(input)).await?;
    let response = lookup::decision(pool, &key, result).await?;
    candidates::saved(pool, actor, &key, response).await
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
            let Some(title) = text(&r["title"]) else {
                continue;
            };
            let artists = list(&r["artists"])
                .iter()
                .filter_map(|a| text(&a["name"]))
                .collect::<Vec<_>>()
                .join(", ");
            ranked.push((
                score,
                id,
                if artists.is_empty() {
                    title
                } else {
                    format!("{artists} — {title}")
                },
            ));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = BTreeSet::new();
    Some(
        ranked
            .into_iter()
            .filter(|(_, id, _)| seen.insert(id.clone()))
            .take(20)
            .map(|(_, id, title)| Choice {
                kind: "recording".into(),
                ids: Claims::from([("musicbrainz".into(), id)]),
                title,
                date: None,
            })
            .collect(),
    )
}
