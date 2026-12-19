//! Reviewed alternate episode orders from provider exports. Multiple placements
//! can address one episode. No match is inferred from a title, date or offset.
use super::{lookup::positive, model::*};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Orders {
    series: Claims,
    episodes: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    ids: Claims,
    title: String,
    date: Option<String>,
    placements: Vec<Placement>,
}

pub fn parse(kind: &str, ids: &Claims, bytes: &[u8]) -> Result<Facts> {
    let Orders { series, episodes } = serde_json::from_slice(bytes)?;
    ensure!(
        !series.is_empty() && series.iter().all(|(k, v)| ids.get(k) == Some(v)),
        "series mismatch"
    );
    ensure!(
        (1..=5000).contains(&episodes.len()),
        "invalid episode count"
    );
    let mut f = Facts::default();
    let mut seen = std::collections::BTreeSet::new();
    for mut row in episodes {
        ensure!(
            !row.title.trim().is_empty() && row.title.len() <= 1024,
            "invalid title"
        );
        ensure!(
            (1..=40).contains(&row.placements.len()),
            "invalid placement count"
        );
        for p in &row.placements {
            ensure!(
                p.season >= 0
                    && !p.episode.is_empty()
                    && p.episode.len() <= 20
                    && !p.scheme.is_empty()
                    && p.scheme.len() <= 48
                    && p.scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_')),
                "invalid placement"
            );
        }
        row.placements.sort();
        row.placements.dedup();
        let scheme = ["tmdb", "tvdb", "tvmaze", "anidb"]
            .into_iter()
            .find(|k| row.ids.get(*k).is_some_and(|s| positive(s)))
            .context("missing episode ID")?;
        let value = row.ids[scheme].clone();
        ensure!(seen.insert((scheme, value.clone())), "duplicate episode ID");
        f.links.push(Link {
            relation: "placement".into(),
            title: row.title,
            date: row.date,
            external_ids: row.ids,
            target: Some(Reference {
                kind: if kind == "anime" {
                    "anime_episode"
                } else {
                    "episode"
                }
                .into(),
                scheme: scheme.into(),
                value,
            }),
            placements: row.placements,
            ..Default::default()
        });
    }
    f.links.sort_by(|a, b| {
        a.placements
            .cmp(&b.placements)
            .then(a.target.cmp(&b.target))
    });
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_dvd_orders_stay_separate() {
        let ids = Claims::from([("tmdb".into(), "17".into())]);
        let body=br#"{"series":{"tmdb":"17"},"episodes":[
            {"title":"First","ids":{"tvdb":"123"},"placements":[{"scheme":"dvd","season":1,"episode":"2"}]},
            {"title":"Second","ids":{"tvdb":"124"},"placements":[{"scheme":"dvd","season":1,"episode":"2"}]}
        ]}"#;
        let f = parse("tv", &ids, body).unwrap();
        assert_eq!(f.links.len(), 2);
        assert_ne!(f.links[0].target, f.links[1].target);
        assert!(parse("tv", &Claims::new(), body).is_err());
    }
}
