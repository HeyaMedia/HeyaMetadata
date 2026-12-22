//! Direct identities only. Names, similar artists and arbitrary URLs cannot link catalogs.
use super::{
    lookup::positive,
    model::*,
    screen::{image, list, text},
};
use crate::movies::SourceKey;
use serde_json::Value;

pub fn wikidata_id(s: &str) -> bool {
    s.strip_prefix('Q').is_some_and(positive)
}
/// The item that answers a request. Wikidata answers a merged ID with the one
/// item that it was merged into.
pub fn wikidata_item<'a>(key: &SourceKey, value: &'a Value) -> Option<&'a Value> {
    let entities = value["entities"].as_object()?;
    let (id, item) = entities
        .get_key_value(&key.external)
        .or_else(|| entities.iter().next().filter(|_| entities.len() == 1))?;
    (item["id"] == id.as_str() && item["type"] == "item").then_some(item)
}

pub fn wikidata(key: &SourceKey, value: &Value) -> Option<Facts> {
    let item = wikidata_item(key, value)?;
    let mut facts = Facts::default();
    facts.ids.insert("wikidata".into(), key.external.clone());
    // Keep actual labels for verified music IDs. Aliases alone (including
    // transliterations, nicknames and former names) are only search terms.
    if matches!(
        key.kind.as_str(),
        "artist" | "release_group" | "release" | "recording" | "work"
    ) && let Some(labels) = item["labels"].as_object()
    {
        for (tag, row) in labels {
            if let Some(locale) = super::lookup::locale(Some(tag))
                && let Some(label) = text(&row["value"])
                && label.len() <= 512
                && row["language"].as_str().is_none_or(|s| s == tag)
            {
                if tag.contains('-') {
                    facts.titles.insert(locale.into(), label);
                } else {
                    facts.titles.entry(locale.into()).or_insert(label);
                }
            }
        }
    }
    for lang in ["en", "da", "ja"] {
        // Labels are search aliases. A short encyclopedia description must
        // never replace an existing plot synopsis or biography.
        if let Some(label) = text(&item["labels"][lang]["value"]) {
            facts.aliases.push(label);
        }
        for alias in list(&item["aliases"][lang]) {
            if let Some(name) = text(&alias["value"]) {
                facts.aliases.push(name);
            }
        }
        let site = format!("{lang}wiki");
        if let Some(url) = text(&item["sitelinks"][&site]["url"])
            .filter(|s| s.starts_with(&format!("https://{lang}.wikipedia.org/wiki/")))
        {
            facts.links.push(Link {
                relation: "url".into(),
                title: url,
                role: Some(site),
                ..Default::default()
            });
        }
    }
    facts.aliases.sort();
    facts.aliases.dedup();
    (!facts.aliases.is_empty() || !facts.titles.is_empty()).then_some(facts)
}

pub fn tidal(key: &SourceKey, v: &Value) -> Option<Facts> {
    let head = &v["data"];
    if key.kind != "artist" {
        if head["type"] != "albums" || head["id"] != key.external {
            return None;
        }
        let mut f = Facts {
            title: Some(text(&head["attributes"]["title"])?),
            date: text(&head["attributes"]["releaseDate"]),
            ..Default::default()
        };
        f.ids.insert("tidal".into(), key.external.clone());
        if key.kind == "release" {
            f.detail = Some(Detail::Release(Release {
                barcode: text(&head["attributes"]["barcodeId"]),
                ..Default::default()
            }));
        }
        return Some(f);
    }
    if head["type"] != "artists" || head["id"] != key.external {
        return None;
    }
    let mut f = Facts {
        title: Some(text(&head["attributes"]["name"])?),
        detail: Some(Detail::Artist(Artist::default())),
        ..Default::default()
    };
    f.ids.insert("tidal".into(), key.external.clone());
    let mut rows = std::collections::BTreeSet::new();
    for row in list(&v["included"]) {
        let Some(id) = text(&row["id"]) else { continue };
        let attrs = &row["attributes"];
        match row["type"].as_str() {
            Some("artists") if id != key.external && positive(&id) && rows.insert(id.clone()) => {
                let Some(title) = text(&attrs["name"]) else {
                    continue;
                };
                f.links.push(Link {
                    relation: "similar".into(),
                    position: Some(rows.len() as i32),
                    title,
                    target: Some(Reference {
                        kind: "artist".into(),
                        scheme: "tidal".into(),
                        value: id,
                    }),
                    ..Default::default()
                });
            }
            Some("artworks") if attrs["mediaType"] == "IMAGE" => {
                let files = list(&attrs["files"]).iter().filter(|r| {
                    r["href"].as_str().is_some_and(|s| {
                        s.starts_with("https://resources.tidal.com/images/")
                            && !s.contains(['?', '#'])
                    })
                });
                let width = |r: &Value| r["meta"]["width"].as_u64().unwrap_or_default();
                if let Some(best) = files.clone().max_by_key(|r| width(r)) {
                    let mut art = image("tidal", "profile", text(&best["href"])?, &best["meta"]);
                    // TIDAL supplies several crops and aspect ratios. Keep the
                    // exact preview URL from the same artwork's file list.
                    art.thumbnail = files
                        .filter(|r| {
                            width(r) > 0 && width(r) < width(best) && r["href"] != best["href"]
                        })
                        .min_by_key(|r| width(r).abs_diff(320))
                        .and_then(|r| text(&r["href"]));
                    f.artwork.push(art);
                }
            }
            _ => {}
        }
    }
    Some(f)
}

pub fn openopus(key: &SourceKey, v: &Value) -> Option<Facts> {
    let work = &v["work"];
    if v["status"]["success"] != "true" || work["id"] != key.external {
        return None;
    }
    let genre = text(&work["genre"]);
    let mut f = Facts {
        title: Some(text(&work["title"])?),
        genres: genre.clone().into_iter().collect(),
        detail: Some(Detail::Work(Work {
            category: genre,
            ..Default::default()
        })),
        ..Default::default()
    };
    f.ids.insert("openopus".into(), key.external.clone());
    let composer = &v["composer"];
    if let Some(id) = text(&composer["id"]).filter(|id| positive(id)) {
        f.links.push(Link {
            relation: "artist".into(),
            role: Some("composer".into()),
            title: text(&composer["complete_name"]).or_else(|| text(&composer["name"]))?,
            target: Some(Reference {
                kind: "artist".into(),
                scheme: "openopus".into(),
                value: id,
            }),
            ..Default::default()
        });
    }
    Some(f)
}

pub fn spotify_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) fn spotify_resource(key: &SourceKey) -> Option<&'static str> {
    if !spotify_id(&key.external) {
        return None;
    }
    match key.kind.as_str() {
        "artist" => Some("artist"),
        "recording" => Some("track"),
        "release" | "release_group" => Some("album"),
        _ => None,
    }
}

// Keep a verified service link. No audio, preview URL or provider artwork.
pub fn spotify(key: &SourceKey, v: &Value) -> Option<Facts> {
    let kind = spotify_resource(key)?;
    let expected = format!("https://open.spotify.com/{kind}/{}", key.external);
    let mut f = Facts::default();
    if v["type"] == "rich" {
        // Never render provider HTML. A title alone cannot establish identity.
        let iframe = v["iframe_url"].as_str()?.split('?').next()?;
        if v["provider_name"] != "Spotify"
            || iframe != format!("https://open.spotify.com/embed/{kind}/{}", key.external)
        {
            return None;
        }
        let alias =
            text(&v["title"]).filter(|s| s.len() <= 512 && !s.chars().any(char::is_control))?;
        f.aliases.push(alias);
    } else {
        if v["id"] != key.external || v["type"] != kind || v["external_urls"]["spotify"] != expected
        {
            return None;
        }
        f.genres = super::music::strings(&v["genres"]);
        if kind == "album" {
            f.date = text(&v["release_date"]);
        }
    }
    f.ids.insert("spotify".into(), key.external.clone());
    f.links.push(Link {
        relation: "url".into(),
        title: expected,
        role: Some("Spotify".into()),
        ..Default::default()
    });
    Some(f)
}
