//! Map provider evidence, keeping work, recording and release-track IDs distinct.
use super::{
    model::*,
    screen::{image, list, names, number, text},
};
use crate::movies::SourceKey;
use reqwest::Url;
use serde_json::Value;
use uuid::Uuid;

/// MusicBrainz merges entities of these kinds. It redirects a lookup of the
/// old ID to the record that remains.
pub fn mergeable(kind: &str) -> bool {
    matches!(kind, "artist" | "release_group" | "release" | "recording")
}

pub fn mbid(value: &str) -> Option<String> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .map(|id| id.to_string())
}

// Artist detail embeds only a short list. Each explicit browse page has
// its own source key and 24-hour cache, without replacing artist detail.
pub(crate) const PAGE_SIZE: u64 = 100;
pub(crate) const MAX_GROUPS: u64 = 2000;
// This MusicBrainz credit collects compilations. Treating it as a performer
// would copy hundreds of thousands of unrelated groups into one profile.
pub(crate) const VARIOUS_ARTISTS: Uuid = uuid::uuid!("89ad4ac3-39f7-470e-963a-56509c546377");
/// MusicBrainz's special purpose artists: entries that stand for no one. Their
/// releases are nobody's discography, so their links list none.
pub(crate) const SPECIAL_PURPOSE: [Uuid; 7] = [
    VARIOUS_ARTISTS,
    uuid::uuid!("125ec42a-7229-4250-afc5-e057484327fe"), // [unknown]
    uuid::uuid!("f731ccc4-e22a-43af-a747-64213329e088"), // [anonymous]
    uuid::uuid!("eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61"), // [no artist]
    uuid::uuid!("9be7f096-97ec-4615-8957-8d40b5dcbc41"), // [traditional]
    uuid::uuid!("314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc"), // [dialogue]
    uuid::uuid!("33cf029c-63b0-41a0-9855-be2a3665fb3b"), // [data]
];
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
        release_type: text(&value["primary-type"]),
        titles: list(&value["aliases"])
            .iter()
            .filter(|a| a["primary"] == true)
            .filter_map(|a| Some((text(&a["locale"])?, text(&a["name"])?)))
            .collect(),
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
        duration_ms: provider_duration(value),
        ..Default::default()
    })
}

fn provider_duration(value: &Value) -> Option<i64> {
    value["length"].as_i64().filter(|ms| *ms > 0)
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
            // An edition can differ from the recording. Only provider data
            // belongs in the shared catalog, even when both lengths are absent.
            item.duration_ms = provider_duration(t).or(item.duration_ms);
            f.links.push(item);
        }
    }
    media.sort_by_key(|m| m.position);
    f.links.sort_by_key(|l| (l.medium, l.position));
    Some(Release {
        // Read from the release group when the document is made.
        primary_type: None,
        media,
        barcode: text(&v["barcode"]),
        country: text(&v["country"]),
        script: text(&v["text-representation"]["script"]),
        language: text(&v["text-representation"]["language"]),
        status: text(&v["status"]),
    })
}

/// Validate links for browser navigation before reading their host or identity.
pub(crate) fn relationship_url(raw: &str) -> Option<Url> {
    let (_, address) = raw.split_once("://")?;
    let authority = address.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let domain = url.domain()?.trim_end_matches('.');
    (matches!(url.scheme(), "https" | "http")
        && domain.contains('.')
        && !domain.ends_with(".localhost")
        && !domain.ends_with(".local"))
    .then_some(url)
}

fn locale(value: &str) -> bool {
    value.len() == 2 && value.bytes().all(|c| c.is_ascii_alphabetic())
}

// Only direct, unambiguous HTTPS links to supported resources supply claims.
fn storefront(kind: &str, raw: &str) -> Option<(&'static str, String)> {
    let url = relationship_url(raw)?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    if url.host_str()? == "www.wikidata.org" {
        let id = url.path().strip_prefix("/wiki/")?;
        return super::optional::wikidata_id(id).then(|| ("wikidata", id.into()));
    }
    let path: Vec<_> = url
        .path()
        .strip_prefix('/')?
        .trim_end_matches('/')
        .split('/')
        .collect();
    if path.iter().any(|segment| segment.is_empty()) {
        return None;
    }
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
            let parts = match path.as_slice() {
                [country, rest @ ..] if locale(country) => rest,
                parts => parts,
            };
            let ([resource, id] | [resource, _, id]) = parts else {
                return None;
            };
            if *resource != section || url.query_pairs().any(|(k, _)| k == "i") {
                return None;
            }
            ("apple", id.strip_prefix("id").unwrap_or(id))
        }
        "www.deezer.com" | "deezer.com" => {
            let (resource, id) = match path.as_slice() {
                [resource, id] => (*resource, *id),
                [lang, resource, id] if locale(lang) => (*resource, *id),
                _ => return None,
            };
            if resource != section {
                return None;
            }
            ("deezer", id)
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
        if kind == "artist"
            && link.role.as_deref().is_some_and(|role| {
                !matches!(
                    role,
                    "discogs"
                        | "download for free"
                        | "free streaming"
                        | "official homepage"
                        | "other databases"
                        | "paid streaming"
                        | "purchase for download"
                        | "streaming"
                        | "wikidata"
                )
            })
        {
            continue;
        }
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

/// Normalize relationship rows from either a MusicBrainz response or mirror.
pub(crate) fn relationship_links(doc: &Value) -> Vec<Link> {
    let mut links = Vec::new();
    for row in list(&doc["relations"]) {
        let target_type = row["target-type"].as_str();
        let role = text(&row["type"]);
        if target_type.is_none_or(|t| t == "url")
            && let Some(url) = row["url"]["resource"].as_str().and_then(relationship_url)
        {
            links.push(Link {
                source: Some("musicbrainz".into()),
                relation: "url".into(),
                title: url.into(),
                role: role.clone(),
                ..Default::default()
            });
        }
        for kind in ["artist", "work", "recording"] {
            if target_type.is_none_or(|t| t == kind)
                && let Some(mut item) = link(&row[kind], kind, kind)
            {
                item.source = Some("musicbrainz".into());
                item.role = role.clone();
                item.date = text(&row["begin"]);
                links.push(item);
            }
        }
        // Keep concert and festival credits without allocating an identity
        // for an event in Heya's artist or recording namespaces.
        if target_type == Some("event")
            && let Some(id) = row["event"]["id"].as_str().and_then(mbid)
            && let Some(title) = text(&row["event"]["name"])
        {
            links.push(Link {
                relation: "event".into(),
                source: Some("musicbrainz".into()),
                title,
                role,
                date: text(&row["event"]["life-span"]["begin"]).or_else(|| text(&row["begin"])),
                external_ids: [("musicbrainz".into(), id)].into(),
                ..Default::default()
            });
        }
    }
    links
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
        f.descriptions
            .insert("und".into(), super::annotation::plain(&value));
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

    f.links.extend(relationship_links(v));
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
            duration_ms: provider_duration(v),
            video: v["video"].as_bool(),
            isrcs: strings(&v["isrcs"]),
            disambiguation,
            explicit: None,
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
    use serde_json::json;

    fn url_relation(role: &str, url: &str) -> Value {
        json!({"target-type":"url", "type":role, "url":{"resource":url}})
    }

    #[test]
    fn artist_url_roles_and_exact_storefront_ids_are_preserved() {
        let id = Uuid::from_u128(1).to_string();
        let key = SourceKey::new("musicbrainz", "artist", &id, "und");
        let urls = [
            (
                "purchase for download",
                "https://itunes.apple.com/nl/artist/id884199",
            ),
            ("free streaming", "https://www.deezer.com/artist/765"),
            ("paid streaming", "https://tidal.com/browse/artist/5123"),
            (
                "free streaming",
                "https://open.spotify.com/artist/0123456789abcdefghijkL",
            ),
            ("discogs", "https://www.discogs.com/artist/11445-Vengaboys"),
            (
                "purchase for download",
                "https://www.qobuz.com/fr-fr/interpreter/vengaboys/123",
            ),
            ("other databases", "https://genius.com/artists/Vengaboys"),
            ("other databases", "https://www.last.fm/music/Vengaboys"),
            ("wikipedia", "https://nl.wikipedia.org/wiki/Vengaboys"),
            ("social network", "https://www.youtube.com/@Vengaboys"),
            ("official homepage", "http://www.vengaboys.com/"),
        ];
        let relations: Vec<_> = urls
            .iter()
            .map(|(role, url)| url_relation(role, url))
            .collect();
        let raw = json!({"id":id, "name":"Vengaboys", "relations":relations});
        let facts = normalize(&key, &raw).unwrap();
        assert_eq!(facts.links.len(), urls.len());
        for (link, (role, url)) in facts.links.iter().zip(urls) {
            assert_eq!(link.relation, "url");
            assert_eq!(link.title, url);
            assert_eq!(link.role.as_deref(), Some(role));
            assert_eq!(link.source.as_deref(), Some("musicbrainz"));
            assert!(link.target.is_none());
            assert!(link.entity_id.is_none());
        }
        assert_eq!(
            facts.ids,
            [
                ("musicbrainz", id.as_str()),
                ("apple", "884199"),
                ("deezer", "765"),
                ("tidal", "5123"),
                ("spotify", "0123456789abcdefghijkL"),
                ("discogs", "11445"),
            ]
            .into_iter()
            .map(|(scheme, id)| (scheme.into(), id.into()))
            .collect()
        );
    }

    #[test]
    fn artist_url_claims_require_one_direct_resource() {
        let relations = [
            url_relation("free streaming", "https://deezer.com/nl/artist/765"),
            url_relation("free streaming", "https://www.deezer.com/artist/765"),
            url_relation("free streaming", "https://www.deezer.com/artist/766"),
            url_relation("free streaming", "https://www.deezer.com/album/767"),
            url_relation(
                "free streaming",
                "https://www.deezer.com/redirect/artist/768",
            ),
            url_relation("official homepage", "http://tidal.com/browse/artist/5123"),
            url_relation(
                "free streaming",
                "https://tidal.com.example.org/browse/artist/5123",
            ),
            url_relation(
                "purchase for download",
                "https://itunes.apple.com/nl/playlist/artist/id884199",
            ),
            url_relation(
                "purchase for download",
                "https://music.apple.com/nl/artist/vengaboys/884199?i=1",
            ),
            url_relation("fanpage", "https://www.discogs.com/artist/11445-Vengaboys"),
        ];
        let links = relationship_links(&json!({"relations":relations}));
        assert_eq!(links.len(), relations.len());
        assert!(crosswalks("artist", &links).is_empty());
        assert_eq!(crosswalks("artist", &links[..2])["deezer"], "765");
    }

    #[test]
    fn artist_relationships_preserve_types_and_validate_targets() {
        let founder = Uuid::from_u128(2);
        let member = Uuid::from_u128(3);
        let raw = json!({"relations":[
            {"target-type":"artist", "type":"founder", "begin":"1997", "artist":{"id":founder, "name":"Same Name"}},
            {"type":"member of band", "artist":{"id":member, "name":"Same Name"}},
            {"target-type":"artist", "type":"founder", "artist":{"id":"unknown", "name":"Invalid"}},
            {"target-type":"artist", "type":"founder", "artist":{"id":Uuid::nil(), "name":"Invalid"}},
            {"target-type":"url", "type":"founder", "artist":{"id":founder, "name":"Wrong type"}},
            {"target-type":"artist", "type":"founder", "url":{"resource":"https://example.org/"}},
        ]});
        let links = relationship_links(&raw);
        assert_eq!(links.len(), 2);
        for (link, id, role) in [
            (&links[0], founder, "founder"),
            (&links[1], member, "member of band"),
        ] {
            assert_eq!(link.relation, "artist");
            assert_eq!(link.title, "Same Name");
            assert_eq!(link.role.as_deref(), Some(role));
            assert_eq!(link.source.as_deref(), Some("musicbrainz"));
            assert_eq!(
                link.target,
                Some(Reference {
                    kind: "artist".into(),
                    scheme: "musicbrainz".into(),
                    value: id.to_string(),
                })
            );
        }
        assert_eq!(links[0].date.as_deref(), Some("1997"));
    }

    #[test]
    fn rejects_urls_with_unsafe_schemes_authorities_and_controls() {
        for url in [
            "//example.org/",
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/hosts",
            "https:example.org",
            "https:///example.org",
            "https://@example.org",
            "https://example.org@bad.example.org",
            "https://user:pass@example.org",
            "https://example.org\\@bad.example.org",
            "https://exam\nple.org",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://host.localhost/",
        ] {
            assert!(relationship_url(url).is_none(), "{url:?}");
            assert!(
                relationship_links(&json!({"relations":[url_relation("official homepage", url)]}))
                    .is_empty()
            );
        }
    }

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
