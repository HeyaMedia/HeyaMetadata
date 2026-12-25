//! One verified show detail with its weekly schedule and neighboring broadcasts.
use super::{
    lookup::positive,
    model::*,
    screen::{self, image, list, number, text},
};
use crate::movies::SourceKey;
use serde_json::Value;

pub fn key(kind: &str, ids: &Claims) -> Option<SourceKey> {
    let external = if let Some(id) = ids.get("tvmaze").filter(|s| positive(s)) {
        id.clone()
    } else if let Some(id) = ids.get("tvdb").filter(|s| positive(s)) {
        format!("tvdb:{id}")
    } else {
        let id = ids.get("imdb").filter(|s| screen::valid_imdb(s, false))?;
        format!("imdb:{id}")
    };
    Some(SourceKey::new("tvmaze", kind, &external, "und"))
}

pub fn lookup(external: &str) -> Option<(&'static str, &str)> {
    match external.split_once(':')? {
        ("tvdb", id) if positive(id) => Some(("thetvdb", id)),
        ("imdb", id) if screen::valid_imdb(id, false) => Some(("imdb", id)),
        _ => None,
    }
}

/// Keep only a numeric ID. Never send a request to an upstream Location.
pub fn redirect(location: &str) -> Option<&str> {
    let id = location
        .strip_prefix("https://api.tvmaze.com/shows/")
        .or_else(|| location.strip_prefix("/shows/"))?;
    positive(id).then_some(id)
}

fn scheduled(v: &Value) -> Option<ScheduledEpisode> {
    let date = text(&v["airdate"]);
    let airstamp = text(&v["airstamp"]);
    if date.is_none() && airstamp.is_none() {
        return None;
    }
    Some(ScheduledEpisode {
        season: number(&v["season"]),
        number: number(&v["number"]),
        title: text(&v["name"]),
        date,
        airstamp,
    })
}

fn broadcast(id: &str, v: &Value) -> Broadcast {
    let country = if v["webChannel"].is_object() {
        &v["webChannel"]["country"]
    } else {
        &v["network"]["country"]
    };
    let days = list(&v["schedule"]["days"])
        .iter()
        .filter_map(text)
        .filter(|s| {
            matches!(
                s.as_str(),
                "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
            )
        })
        .take(7)
        .collect();
    Broadcast {
        network: text(&v["network"]["name"]),
        web_channel: text(&v["webChannel"]["name"]),
        country: text(&country["code"]),
        timezone: text(&country["timezone"]),
        days,
        time: text(&v["schedule"]["time"]),
        previous: scheduled(&v["_embedded"]["previousepisode"]),
        next: scheduled(&v["_embedded"]["nextepisode"]),
        official_site: text(&v["officialSite"]),
        source_url: format!("https://www.tvmaze.com/shows/{id}"),
    }
}

pub fn detail(key: &SourceKey, v: &Value) -> Option<Facts> {
    if v["id"].as_i64()?.to_string() != key.external {
        return None;
    }
    let mut f = Facts {
        title: Some(text(&v["name"])?),
        date: text(&v["premiered"]),
        genres: super::episodic::strings(&v["genres"]),
        ..Default::default()
    };
    f.ids.insert("tvmaze".into(), key.external.clone());
    if let Some(imdb) = text(&v["externals"]["imdb"]).filter(|s| screen::valid_imdb(s, false)) {
        f.ids.insert("imdb".into(), imdb);
    }
    if let Some(tvdb) = v["externals"]["thetvdb"].as_i64().filter(|n| *n > 0) {
        f.ids.insert("tvdb".into(), tvdb.to_string());
    }
    if let Some(img) = text(&v["image"]["original"]) {
        f.artwork.push(image("tvmaze", "poster", img, &v["image"]));
    }
    if let Some(value) = v["rating"]["average"].as_f64() {
        f.ratings.push(Rating {
            source: "tvmaze".into(),
            system: "TVmaze".into(),
            value,
            scale: 10.0,
            votes: None,
        });
    }
    if let Some(title) = text(&v["network"]["name"]) {
        f.links.push(Link {
            relation: "network".into(),
            title,
            ..Default::default()
        });
    }
    for entry in list(&v["_embedded"]["cast"]) {
        let Some(name) = text(&entry["person"]["name"]) else {
            continue;
        };
        let target = entry["person"]["id"].as_i64().map(|n| Reference {
            kind: "person".into(),
            scheme: "tvmaze".into(),
            value: n.to_string(),
        });
        f.links.push(Link {
            relation: "cast".into(),
            title: name,
            // The birthday, which also tells two people of a name apart.
            date: text(&entry["person"]["birthday"]),
            target,
            character: text(&entry["character"]["name"]),
            // Shown only while nobody has a better one, with TVmaze's credit.
            image: text(&entry["person"]["image"]["original"]),
            ..Default::default()
        });
    }
    let broadcast = broadcast(&key.external, v);
    let series = Series {
        status: text(&v["status"]),
        format: text(&v["type"]),
        last_air_date: text(&v["ended"]),
        homepage: text(&v["officialSite"]),
        next_air_date: broadcast.next.as_ref().and_then(|e| e.date.clone()),
        broadcast: Some(broadcast),
        runtimes: number(&v["runtime"]).into_iter().collect(),
        ..Default::default()
    };
    f.detail = Some(if key.kind == "anime" {
        Detail::Anime(series)
    } else {
        Detail::Tv(series)
    });
    Some(f)
}
