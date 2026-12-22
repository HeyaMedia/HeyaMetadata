//! One set of provider sections for discovery, explicit requests, coverage,
//! automatic enrichment and dispatch. Only confirmed IDs form source keys.
use super::{Claims, SourceKey, Uuid, positive};
use crate::catalog;

// Paged release groups and scoped anime entries require additional evidence.
// Neither is a free-form section on an installation's initial request.
fn sections(kind: &str) -> impl Iterator<Item = &'static str> {
    const SERIES: &[&str] = &[
        "artwork",
        "ratings",
        "watch",
        "tvdb",
        "tvmaze",
        "numbering",
        "trakt",
    ];
    const ALBUM: &[&str] = &["artwork", "apple", "deezer", "spotify", "tidal", "discogs"];
    let additional: &[&str] = match kind {
        "movie" => &["artwork", "ratings", "watch", "tvdb", "trakt"],
        "tv" | "anime" => SERIES,
        "season" | "anime_season" => &["watch"],
        "episode" | "anime_episode" => &["ratings"],
        "person" => &["tvdb"],
        "collection" => &[],
        "artist" => &[
            "musicbrainz",
            "artwork",
            "apple",
            "deezer",
            "discography",
            "top_tracks",
            "similar",
            "discogs",
            "lastfm",
            "tidal",
            "listenbrainz",
            "lastfm_similar",
            "apple_similar",
            "spotify",
            "release_groups",
        ],
        "release" | "release_group" => ALBUM,
        "recording" => &[
            "apple",
            "deezer",
            "spotify",
            "listenbrainz",
            "lastfm_similar",
            "lyrics",
        ],
        "work" => &["openopus"],
        _ => &[],
    };
    ["detail", "wikidata"]
        .into_iter()
        .chain(additional.iter().copied())
        .chain((kind == "anime").then_some("anime_lists"))
}

pub(in crate::catalog) fn valid_section(kind: &str, name: &str) -> bool {
    !catalog::books::is_book(kind)
        && heya_metadata_api::KINDS.contains(&kind)
        && sections(kind).any(|s| s == name)
}

pub(in crate::catalog) fn automatic(kind: &str, ids: &Claims) -> Vec<(&'static str, SourceKey)> {
    let mut jobs = Vec::new();
    if catalog::books::is_book(kind) {
        return jobs;
    }
    for section in sections(kind) {
        // Artist details are either verified MBIDs or the two-step store URL lookup.
        // The local mirror already includes release groups in the artist snapshot.
        if (section == "detail" && kind == "artist")
            || (section == "release_groups" && crate::musicbrainz::read_enabled())
        {
            continue;
        }
        let Some(key) = queued_key(kind, ids, "en-US", section, None) else {
            continue;
        };
        if !jobs.iter().any(|(_, other)| other == &key) {
            jobs.push((section, key));
        }
    }
    jobs
}

pub fn primary(kind: &str, ids: &Claims, lang: &str) -> Option<SourceKey> {
    match kind {
        kind if catalog::music::endpoint(kind).is_some() && !ids.contains_key("musicbrainz") => {
            ["apple", "deezer", "discogs", "tidal", "openopus"]
                .into_iter()
                .find_map(|s| catalog::extras::key(s, kind, ids))
        }
        kind if catalog::music::endpoint(kind).is_some() => Some(SourceKey::new(
            "musicbrainz",
            kind,
            &catalog::music::mbid(ids.get("musicbrainz")?)?,
            "und",
        )),
        "movie" | "person" | "collection" | "tv" | "anime" => {
            if let Some(id) = ids.get("tmdb").filter(|id| positive(id)) {
                Some(SourceKey::new("tmdb", kind, id, lang))
            } else if matches!(kind, "tv" | "anime")
                && let Some(id) = ids.get("tvmaze").filter(|s| positive(s))
            {
                Some(SourceKey::new("tvmaze", kind, id, "und"))
            } else {
                section_key(kind, ids, lang, "tvdb")
            }
        }
        "season" | "episode" | "anime_season" | "anime_episode" => {
            let Some(path) = ids.get("tmdb_order") else {
                return section_key(kind, ids, lang, "tvdb");
            };
            catalog::episodic::parent_path(path, kind.ends_with("episode"))?;
            Some(SourceKey::new("tmdb", kind, path, lang))
        }
        _ => None,
    }
}

pub(in crate::catalog) fn section_key(
    kind: &str,
    ids: &Claims,
    lang: &str,
    section: &str,
) -> Option<SourceKey> {
    if kind == "artist" && section.starts_with("release_groups:") {
        return catalog::music::group_key(ids, section);
    }
    if !valid_section(kind, section) {
        return None;
    }
    match section {
        "detail" => primary(kind, ids, lang),
        "listenbrainz" | "lastfm_similar" | "apple_similar" | "trakt" => {
            catalog::suggestions::key(section, kind, ids)
        }
        "musicbrainz" => ids
            .get("musicbrainz")
            .and_then(|id| catalog::music::mbid(id))
            .map(|id| SourceKey::new("musicbrainz", "artist", &id, "und")),
        "release_groups" => catalog::music::group_key(ids, section),
        "artwork" if matches!(kind, "release" | "release_group" | "artist") => {
            ids.get("musicbrainz").map(|s| {
                SourceKey::new(
                    if kind == "artist" {
                        "fanart"
                    } else {
                        "coverart"
                    },
                    kind,
                    s,
                    "und",
                )
            })
        }
        "watch" => catalog::watch::key(kind, ids),
        "numbering" => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("thexem", kind, s, "und")),
        "tvmaze" => catalog::tvmaze::key(kind, ids),
        "tvdb" => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("tvdb", kind, s, "und")),
        "artwork" => ids
            .get(if kind == "movie" { "tmdb" } else { "tvdb" })
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("fanart", kind, s, "und")),
        "anime_lists" => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("anime_lists", kind, s, "und")),
        "ratings" => ids
            .get("imdb")
            .filter(|s| catalog::screen::valid_imdb(s, false))
            .map(|v| SourceKey::new("omdb", kind, v, "und")),
        _ => catalog::extras::key(section, kind, ids),
    }
}

pub(in crate::catalog) fn queued_key(
    kind: &str,
    ids: &Claims,
    language: &str,
    section: &str,
    mbid: Option<Uuid>,
) -> Option<SourceKey> {
    if section != "musicbrainz" || kind != "artist" || ids.contains_key("musicbrainz") {
        return section_key(kind, ids, language, section);
    }
    if let Some(id) = mbid.filter(|id| !id.is_nil()) {
        return Some(SourceKey::new("musicbrainz", kind, &id.to_string(), "und"));
    }
    // Only a URL constructed from an existing provider claim can be used.
    let url = if let Some(id) = ids.get("deezer").filter(|s| positive(s)) {
        format!("https://www.deezer.com/artist/{id}")
    } else {
        format!(
            "https://music.apple.com/us/artist/{}",
            ids.get("apple").filter(|s| positive(s))?
        )
    };
    Some(SourceKey::new("musicbrainz", "artist_url", &url, "und"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn supported_sections_resolve_identically_for_manual_and_automatic_requests() {
        for kind in heya_metadata_api::KINDS
            .into_iter()
            .filter(|k| !catalog::books::is_book(k))
        {
            let order = if kind.ends_with("episode") {
                "123/0/1"
            } else {
                "123/0"
            };
            let ids: Claims = [
                ("tmdb", "123"),
                ("tvdb", "456"),
                ("tmdb_order", order),
                ("tvmaze", "789"),
                ("wikidata", "Q1"),
                ("imdb", "tt1234567"),
                ("musicbrainz", "5bb4e402-7519-40fb-b869-926f3a5a01b4"),
                ("apple", "1"),
                ("deezer", "2"),
                ("tidal", "3"),
                ("discogs", "4"),
                ("openopus", "5"),
                ("spotify", "0123456789ABCDEFGHIJKL"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
            let mut seen = BTreeSet::new();
            for section in sections(kind) {
                assert!(seen.insert(section), "{kind} {section}");
                let expected = section_key(kind, &ids, "en-US", section)
                    .unwrap_or_else(|| panic!("{kind} {section}"));
                assert_eq!(expected.kind, kind);
                assert_eq!(
                    queued_key(kind, &ids, "en-US", section, None),
                    Some(expected)
                );
            }
            let jobs = automatic(kind, &ids);
            assert!(
                jobs.iter()
                    .any(|(_, key)| Some(key) == primary(kind, &ids, "en-US").as_ref()),
                "{kind}"
            );
            for (i, (section, key)) in jobs.iter().enumerate() {
                assert!(seen.contains(section));
                assert!(!jobs[..i].iter().any(|(_, k)| k == key));
            }
            assert!(automatic(kind, &Claims::new()).is_empty());
            assert!(section_key(kind, &ids, "en-US", "undeclared").is_none());
        }
    }

    #[test]
    fn only_artist_plans_can_reverse_lookup_an_existing_storefront() {
        let ids = Claims::from([("deezer".into(), "123".into())]);
        let key = queued_key("artist", &ids, "en-US", "musicbrainz", None).unwrap();
        assert_eq!(key.kind, "artist_url");
        assert!(queued_key("recording", &ids, "en-US", "musicbrainz", None).is_none());
        assert!(
            primary(
                "collection",
                &Claims::from([("tvdb".into(), "1".into())]),
                "en-US"
            )
            .is_none()
        );
    }
}
