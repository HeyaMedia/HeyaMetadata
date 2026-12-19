//! Map provider evidence, keeping work, recording and release-track IDs distinct.
use super::{
    model::*,
    screen::{image, list, names, number, text},
};
use crate::movies::SourceKey;
use serde_json::Value;
use uuid::Uuid;

pub fn mbid(value: &str) -> Option<String> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .map(|id| id.to_string())
}

// Artist detail embeds only a short list. Each explicit browse page has
// its own source key and 24-hour cache, without replacing artist detail.
pub(crate) const PAGE_SIZE: u64 = 100;
const MAX_GROUPS: u64 = 2000;
pub(super) fn group_key(ids: &Claims, section: &str) -> Option<SourceKey> {
    let artist = mbid(ids.get("musicbrainz")?)?;
    let offset = if section == "release_groups" {
        0
    } else {
        let value = section.strip_prefix("release_groups:")?;
        let n = value.parse::<u64>().ok()?;
        if n.to_string() != value || !n.is_multiple_of(PAGE_SIZE) || n >= MAX_GROUPS {
            return None;
        }
        n
    };
    Some(SourceKey::new(
        "musicbrainz",
        "artist",
        &format!("{artist}/release-groups/{offset:04}"),
        "und",
    ))
}

pub fn group_address(key: &SourceKey) -> Option<(String, u64)> {
    if key.kind != "artist" || key.provider != "musicbrainz" {
        return None;
    }
    let (artist, offset) = key.external.split_once("/release-groups/")?;
    let n = offset.parse::<u64>().ok()?;
    if n >= MAX_GROUPS || !n.is_multiple_of(PAGE_SIZE) || offset != format!("{n:04}") {
        return None;
    }
    Some((mbid(artist)?, n))
}

fn release_groups(id: String, offset: u64, v: &Value) -> Option<Facts> {
    let total = v["release-group-count"].as_u64()?;
    let entries = v["release-groups"].as_array()?;
    if v["release-group-offset"].as_u64()? != offset
        || offset > total
        || entries.len() as u64 != (total - offset).min(PAGE_SIZE)
    {
        return None;
    }
    let mut facts = Facts::default();
    let mut seen = std::collections::BTreeSet::new();
    for row in entries {
        let group = link(row, "release_group", "release_group")?;
        // The browse envelope doesn't echo its artist. Require the exact
        // artist credit on every group, never infer it from a name.
        if !group.credits.iter().any(|c| c.id.as_ref() == Some(&id))
            || !seen.insert(group.target.as_ref()?.value.clone())
        {
            return None;
        }
        facts.links.push(group);
    }
    facts.ids.insert("musicbrainz".into(), id);
    facts
        .metrics
        .insert("musicbrainz.release_groups.total".into(), total);
    facts.metrics.insert(
        "musicbrainz.release_groups.through".into(),
        offset + entries.len() as u64,
    );
    Some(facts)
}

pub fn endpoint(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "artist" => (
            "artist",
            "aliases+annotation+artist-rels+genres+tags+url-rels+release-groups+ratings",
        ),
        "release_group" => (
            "release-group",
            "aliases+annotation+artist-credits+genres+ratings+releases+tags+url-rels",
        ),
        "release" => (
            "release",
            "artist-credits+artist-rels+discids+genres+isrcs+labels+media+recordings+recording-level-rels+release-groups+tags+url-rels+work-rels",
        ),
        "recording" => (
            "recording",
            "artist-credits+artist-rels+genres+isrcs+ratings+releases+tags+url-rels+work-rels",
        ),
        "work" => ("work", "artist-rels+work-rels"),
        _ => return None,
    })
}

pub fn strings(v: &Value) -> Vec<String> {
    let mut values: Vec<_> = list(v).iter().filter_map(text).collect();
    values.sort();
    values.dedup();
    values
}

fn credits(v: &Value) -> Vec<Credit> {
    list(&v["artist-credit"])
        .iter()
        .filter_map(|c| {
            Some(Credit {
                name: text(&c["name"]).or_else(|| text(&c["artist"]["name"]))?,
                id: text(&c["artist"]["id"]).and_then(|s| mbid(&s)),
                join_phrase: c["joinphrase"].as_str().unwrap_or("").into(),
            })
        })
        .collect()
}

fn link(value: &Value, kind: &str, relation: &str) -> Option<Link> {
    let id = mbid(&text(&value["id"])?)?;
    let title = text(&value["title"]).or_else(|| text(&value["name"]))?;
    Some(Link {
        relation: relation.into(),
        title,
        target: Some(Reference {
            kind: kind.into(),
            scheme: "musicbrainz".into(),
            value: id,
        }),
        date: text(&value["date"]).or_else(|| text(&value["first-release-date"])),
        role: if kind == "release_group" {
            let types = strings(&value["secondary-types"]);
            if types.is_empty() {
                text(&value["primary-type"])
            } else {
                Some(types.join(" · "))
            }
        } else if kind == "release" {
            text(&value["country"])
        } else {
            None
        },
        credits: credits(value),
        duration_ms: value["length"].as_i64(),
        ..Default::default()
    })
}

fn release(f: &mut Facts, v: &Value) -> Option<Release> {
    f.links
        .extend(link(&v["release-group"], "release_group", "album"));
    for label in list(&v["label-info"]) {
        if let Some(mut item) = link(&label["label"], "label", "label") {
            if let Some(n) = text(&label["catalog-number"]) {
                item.external_ids.insert("catalog_number".into(), n);
            }
            f.links.push(item);
        }
    }
    let mut media = Vec::new();
    for disc in list(&v["media"]) {
        let position = number(&disc["position"])?;
        media.push(Medium {
            position,
            format: text(&disc["format"]),
            title: text(&disc["title"]),
            track_count: number(&disc["track-count"]),
            disc_ids: names(&disc["discs"], "id"),
        });
        for t in list(&disc["tracks"]) {
            let mut item = link(&t["recording"], "recording", "track")?;
            item.medium = Some(position);
            item.position = number(&t["position"]);
            item.track_number = text(&t["number"]);
            if let Some(title) = text(&t["title"]) {
                item.title = title;
            }
            if let Some(id) = text(&t["id"]).and_then(|s| mbid(&s)) {
                item.external_ids.insert("track".into(), id);
            }
            let codes = strings(&t["recording"]["isrcs"]);
            if !codes.is_empty() {
                item.external_ids.insert("isrc".into(), codes.join(","));
            }
            if t["artist-credit"].is_array() {
                item.credits = credits(t);
            }
            if let Some(length) = t["length"].as_i64() {
                item.duration_ms = Some(length);
            }
            f.links.push(item);
        }
    }
    media.sort_by_key(|m| m.position);
    f.links.sort_by_key(|l| (l.medium, l.position));
    Some(Release {
        media,
        barcode: text(&v["barcode"]),
        country: text(&v["country"]),
        script: text(&v["text-representation"]["script"]),
        language: text(&v["text-representation"]["language"]),
        status: text(&v["status"]),
    })
}

// A direct MusicBrainz URL relation can assert a storefront ID. Parsed
// artist names, equal barcodes and shared ISRCs are never identity claims.
fn storefront(kind: &str, raw: &str) -> Option<(&'static str, String)> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.host_str()? == "www.wikidata.org" {
        let id = url.path().strip_prefix("/wiki/")?;
        return super::optional::wikidata_id(id).then(|| ("wikidata", id.into()));
    }
    let path = url
        .path()
        .trim_end_matches('/')
        .split('/')
        .skip(1)
        .collect::<Vec<_>>();
    let section = match kind {
        "artist" => "artist",
        "recording" => "track",
        "release" | "release_group" => "album",
        _ => return None,
    };
    let (source, id) = match url.host_str()? {
        "open.spotify.com" => {
            let [resource, id] = path.as_slice() else {
                return None;
            };
            return (*resource == section && super::optional::spotify_id(id))
                .then(|| ("spotify", (*id).into()));
        }
        "tidal.com" | "www.tidal.com" | "listen.tidal.com"
            if matches!(kind, "artist" | "release_group" | "release") =>
        {
            let ([resource, id] | ["browse", resource, id]) = path.as_slice() else {
                return None;
            };
            if *resource != section {
                return None;
            }
            ("tidal", *id)
        }
        "music.apple.com" | "itunes.apple.com"
            if matches!(kind, "artist" | "release" | "release_group") =>
        {
            if !path.contains(&section) || url.query_pairs().any(|(k, _)| k == "i") {
                return None;
            }
            ("apple", path.last()?.trim_start_matches("id"))
        }
        "www.deezer.com" | "deezer.com" => {
            let ([resource, id] | [_, resource, id]) = path.as_slice() else {
                return None;
            };
            if *resource != section {
                return None;
            }
            ("deezer", *id)
        }
        "www.discogs.com" | "discogs.com" => {
            let [resource, id] = path.as_slice() else {
                return None;
            };
            let expected = match kind {
                "release_group" => "master",
                "release" => "release",
                "artist" => "artist",
                _ => return None,
            };
            if *resource != expected {
                return None;
            }
            ("discogs", id.split('-').next()?)
        }
        _ => return None,
    };
    super::lookup::positive(id).then(|| (source, id.into()))
}

pub fn crosswalks(kind: &str, links: &[Link]) -> Claims {
    let mut external = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    for link in links.iter().filter(|l| l.relation == "url") {
        if let Some((scheme, id)) = storefront(kind, &link.title) {
            external.entry(scheme).or_default().insert(id);
        }
    }
    external
        .into_iter()
        .filter_map(|(scheme, values)| {
            if values.len() == 1 {
                Some((scheme.into(), values.into_iter().next()?))
            } else {
                None
            }
        })
        .collect()
}

pub fn normalize(key: &SourceKey, v: &Value) -> Option<Facts> {
    if let Some((id, offset)) = group_address(key) {
        return release_groups(id, offset, v);
    }
    if mbid(&text(&v["id"])?)? != key.external {
        return None;
    }
    let mut f = Facts {
        title: Some(text(&v["title"]).or_else(|| text(&v["name"]))?),
        aliases: names(&v["aliases"], "name"),
        genres: names(&v["genres"], "name"),
        date: text(&v["date"]).or_else(|| text(&v["first-release-date"])),
        ..Default::default()
    };
    f.ids.insert("musicbrainz".into(), key.external.clone());
    if let Some(value) = text(&v["annotation"]) {
        f.descriptions.insert("und".into(), value);
    }
    for a in list(&v["aliases"]) {
        if let (Some(locale), Some(name)) = (text(&a["locale"]), text(&a["name"]))
            && a["primary"] == true
        {
            f.titles.insert(locale, name);
        }
    }
    if let Some(value) = v["rating"]["value"]
        .as_f64()
        .filter(|n| (0.0..=5.0).contains(n))
    {
        f.ratings.push(Rating {
            source: "musicbrainz".into(),
            system: "MusicBrainz".into(),
            value,
            scale: 5.0,
            votes: v["rating"]["votes-count"].as_u64(),
        });
    }
    for (i, c) in credits(v).into_iter().enumerate() {
        f.links.push(Link {
            relation: "artist_credit".into(),
            title: c.name.clone(),
            position: Some(i as i32),
            target: c.id.as_ref().map(|value| Reference {
                kind: "artist".into(),
                scheme: "musicbrainz".into(),
                value: value.clone(),
            }),
            credits: vec![c],
            ..Default::default()
        });
    }
    for (field, kind) in [("release-groups", "release_group"), ("releases", "release")] {
        for item in list(&v[field]) {
            f.links.extend(link(item, kind, kind));
        }
    }

    for r in list(&v["relations"]) {
        if let Some(url) = text(&r["url"]["resource"]).filter(|s| s.starts_with("https://")) {
            f.links.push(Link {
                relation: "url".into(),
                title: url,
                role: text(&r["type"]),
                ..Default::default()
            });
        }
        for kind in ["artist", "work", "recording"] {
            if let Some(mut l) = link(&r[kind], kind, kind) {
                l.role = text(&r["type"]);
                l.date = text(&r["begin"]);
                f.links.push(l);
            }
        }
    }
    f.ids.extend(crosswalks(&key.kind, &f.links));
    let disambiguation = text(&v["disambiguation"]);
    f.detail = Some(match key.kind.as_str() {
        "artist" => {
            f.date = text(&v["life-span"]["begin"]);
            Detail::Artist(Artist {
                category: text(&v["type"]),
                gender: text(&v["gender"]),
                sort_name: text(&v["sort-name"]),
                area: text(&v["area"]["name"]),
                country: text(&v["country"]),
                ended: v["life-span"]["ended"].as_bool(),
                end_date: text(&v["life-span"]["end"]),
                disambiguation,
            })
        }
        "release_group" => Detail::ReleaseGroup(Album {
            primary_type: text(&v["primary-type"]),
            secondary_types: strings(&v["secondary-types"]),
            disambiguation,
        }),
        "release" => Detail::Release(release(&mut f, v)?),
        "recording" => Detail::Recording(Recording {
            duration_ms: v["length"].as_i64(),
            video: v["video"].as_bool(),
            isrcs: strings(&v["isrcs"]),
            disambiguation,
        }),
        "work" => Detail::Work(Work {
            category: text(&v["type"]),
            iswcs: strings(&v["iswcs"]),
            languages: strings(&v["languages"]),
        }),
        _ => return None,
    });
    Some(f)
}

pub fn covers(key: &SourceKey, v: &Value) -> Option<Facts> {
    let mut f = Facts::default();
    let release = text(&v["release"])?;
    if release.trim_end_matches('/').rsplit('/').next()? != key.external {
        return None;
    }
    f.ids.insert("musicbrainz".into(), key.external.clone());
    for art in list(&v["images"]) {
        if let Some(path) = text(&art["image"])
            .filter(|s| s.starts_with("https://") || s.starts_with("http://coverartarchive.org/"))
        {
            let kind = if art["front"] == true {
                "front"
            } else if art["back"] == true {
                "back"
            } else {
                "artwork"
            };
            f.artwork.push(image(
                "coverart",
                kind,
                path.replacen("http://", "https://", 1),
                art,
            ));
        }
    }
    (!f.artwork.is_empty()).then_some(f)
}

// CAA's metadata API delegates an index to archive.org and then a shard.
// Each hop is separately admitted and charged. We never follow image links.
pub fn archive_id(location: &str) -> Option<String> {
    if location.len() > 512 {
        return None;
    }
    let url = reqwest::Url::parse(location).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let parts: Vec<_> = url.path_segments()?.collect();
    let dir = match parts.as_slice() {
        ["download", dir, "index.json"] if host == "archive.org" => dir,
        [disk, "items", dir, "index.json"]
            if host.ends_with(".archive.org")
                && !disk.is_empty()
                && disk.bytes().all(|c| c.is_ascii_digit()) =>
        {
            dir
        }
        _ => return None,
    };
    let id = dir.strip_prefix("mbid-")?;
    mbid(id).filter(|s| s == id)
}

pub fn transfer(key: &SourceKey, current: Option<&str>, location: &str) -> bool {
    let Some(id) = archive_id(location) else {
        return false;
    };
    match current {
        None => {
            location.starts_with("https://archive.org/download/")
                && (key.kind == "release_group" || id == key.external)
        }
        Some(previous) => {
            previous.starts_with("https://archive.org/download/")
                && !location.starts_with("https://archive.org/")
                && archive_id(previous).as_ref() == Some(&id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_same_archive_index_can_be_followed() {
        let id = "31765b9f-e969-4257-855f-c7ea1f657b2a";
        let key = SourceKey::new("coverart", "release", id, "und");
        let archive = format!("https://archive.org/download/mbid-{id}/index.json");
        let shard = format!("https://dn721702.ca.archive.org/0/items/mbid-{id}/index.json");
        assert!(transfer(&key, None, &archive));
        assert!(transfer(&key, Some(&archive), &shard));
        assert!(!transfer(&key, Some(&shard), &shard));
        for bad in [
            shard.replace("archive.org", "archive.org.example"),
            shard.replace("31765", "41765"),
            shard.replace("https:", "http:"),
            format!("{shard}?ignored"),
            shard.replace("index.json", "art.jpg"),
        ] {
            assert!(!transfer(&key, Some(&archive), &bad));
        }
    }
}
