//! A TVDB number is meaningful only in the aired order of its own series.
use super::{
    model::*,
    screen::{image, list, number, text},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn id(v: &Value) -> Option<String> {
    v.as_u64().filter(|n| *n > 0).map(|n| n.to_string())
}

fn still(v: &Value) -> Option<String> {
    text(&v["image"]).filter(|s| s.starts_with("https://artworks.thetvdb.com/"))
}

fn locale(value: &str) -> Option<&str> {
    Some(match value {
        "eng" => "en-US",
        "jpn" => "ja-JP",
        "dan" => "da-DK",
        "fra" => "fr-FR",
        "deu" => "de-DE",
        "spa" => "es-ES",
        "ita" => "it-IT",
        "kor" => "ko-KR",
        "zho" => "zh-CN",
        "por" => "pt-PT",
        "nld" => "nl-NL",
        "swe" => "sv-SE",
        "nor" => "no-NO",
        "fin" => "fi-FI",
        "pol" => "pl-PL",
        "rus" => "ru-RU",
        short if short.len() == 2 && short.bytes().all(|c| c.is_ascii_lowercase()) => short,
        _ => return None,
    })
}

pub(super) fn episode(v: &Value, anime: bool) -> Option<Facts> {
    let season = number(&v["seasonNumber"]).filter(|n| *n >= 0)?;
    let episode = number(&v["number"]).filter(|n| *n > 0)?;
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), id(&v["id"])?);
    let detail = Episode {
        series_id: id(&v["seriesId"])?,
        season,
        episode,
        category: None,
        production_code: text(&v["productionCode"]),
        runtime: number(&v["runtime"]).filter(|n| *n > 0),
    };
    facts.detail = Some(if anime {
        Detail::AnimeEpisode(detail)
    } else {
        Detail::Episode(detail)
    });
    facts.date = text(&v["aired"]);
    facts.original_title = text(&v["name"]);
    if let Some(summary) = text(&v["overview"]) {
        facts.descriptions.insert("und".into(), summary);
    }
    for (field, key, values) in [
        ("nameTranslations", "name", &mut facts.titles),
        ("overviewTranslations", "overview", &mut facts.descriptions),
    ] {
        for row in list(&v["translations"][field]) {
            if let Some(lang) = row["language"].as_str().and_then(locale)
                && let Some(s) = text(&row[key])
            {
                values.entry(lang.to_owned()).or_insert(s);
            }
        }
    }
    facts.title = facts
        .titles
        .get("en-US")
        .cloned()
        .or_else(|| facts.original_title.clone())
        .or_else(|| Some(format!("Episode {episode}")));
    facts.aliases = facts
        .titles
        .values()
        .cloned()
        .chain(facts.original_title.clone())
        .collect();
    if let Some(url) = still(v) {
        facts.artwork.push(image("tvdb", "still", url, v));
    }
    for remote in list(&v["remoteIds"]) {
        if matches!(remote["sourceName"].as_str(), Some("IMDB" | "IMDb"))
            && let Some(value) = text(&remote["id"]).filter(|s| super::screen::valid_imdb(s, false))
        {
            facts.ids.insert("imdb".into(), value);
        }
    }
    Some(facts)
}

pub(super) fn placement(v: &Value, root: &str, season: i32, n: i32, anime: bool) -> Option<Link> {
    if season < 0 || n <= 0 || (!v["seriesId"].is_null() && id(&v["seriesId"])?.as_str() != root) {
        return None;
    }
    Some(Link {
        relation: "placement".into(),
        title: text(&v["name"]).unwrap_or_else(|| format!("Episode {n}")),
        target: Some(Reference {
            kind: if anime { "anime_episode" } else { "episode" }.into(),
            scheme: "tvdb".into(),
            value: id(&v["id"])?,
        }),
        date: text(&v["aired"]),
        image: still(v),
        duration_ms: number(&v["runtime"])
            .filter(|n| *n > 0)
            .map(|n| i64::from(n) * 60_000),
        placements: vec![Placement {
            scheme: "tvdb".into(),
            season,
            episode: n.to_string(),
            absolute: number(&v["absoluteNumber"])
                .filter(|n| *n > 0)
                .map(|n| n.to_string()),
        }],
        ..Default::default()
    })
}

pub(super) fn season(v: &Value, anime: bool) -> Option<Facts> {
    if v["type"]["type"] != "official" {
        return None;
    }
    let root = id(&v["seriesId"])?;
    let s = number(&v["number"]).filter(|n| *n >= 0)?;
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), id(&v["id"])?);
    facts.title = Some(format!("Season {s}"));
    let mut slots = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for ep in list(&v["episodes"]) {
        if number(&ep["seasonNumber"]) != Some(s) || id(&ep["seriesId"]).as_deref() != Some(&root) {
            continue;
        }
        let n = number(&ep["number"])?;
        let mut link = placement(ep, &root, s, n, anime)?;
        link.position = Some(n);
        link.relation = "episode".into();
        link.overview = text(&ep["overview"]);
        if !ids.insert(id(&ep["id"])?) || slots.insert(n, link).is_some() {
            return None;
        }
    }
    facts.links = slots.into_values().collect();
    let data = Season {
        series_id: root,
        number: s,
        episode_count: Some(facts.links.len().try_into().ok()?),
        anidb_entry: None,
    };
    facts.detail = Some(if anime {
        Detail::AnimeSeason(data)
    } else {
        Detail::Season(data)
    });
    Some(facts)
}
