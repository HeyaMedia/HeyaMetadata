use super::model::*;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug)]
pub struct Input {
    pub provider: String,
    pub language: String,
    pub external: String,
    pub facts: Facts,
}

fn locale_rank(value: &str, requested: &str) -> u8 {
    if value == requested {
        0
    } else if value.split('-').next() == requested.split('-').next() {
        1
    } else if value == "und" {
        2
    } else if value == "en-US" {
        3
    } else {
        4
    }
}

fn pick(inputs: &[&Input], requested: &str, summary: bool) -> Option<(String, Evidence)> {
    let mut choices = Vec::new();
    for (priority, src) in inputs.iter().enumerate() {
        let translations = if summary {
            &src.facts.descriptions
        } else {
            &src.facts.titles
        };
        let mut offer = |locale: &str, text: &str, rank: u8, rule: &str| {
            if !text.trim().is_empty() {
                choices.push((
                    (rank, priority, locale.to_owned()),
                    (
                        text.to_owned(),
                        Evidence {
                            source: src.provider.clone(),
                            language: (locale != "und").then(|| locale.to_owned()),
                            rule: rule.into(),
                        },
                    ),
                ));
            }
        };
        for (locale, text) in translations {
            let rank = locale_rank(locale, requested);
            offer(
                locale,
                text,
                rank,
                if rank == 0 {
                    "requested_locale"
                } else if rank == 1 {
                    "base_language"
                } else {
                    "fallback"
                },
            );
        }
        if !summary {
            if let Some(title) = &src.facts.title {
                let rank = locale_rank(&src.language, requested);
                offer(
                    &src.language,
                    title,
                    rank,
                    if rank == 0 {
                        "requested_locale"
                    } else {
                        "source_title"
                    },
                );
            }
            if let Some(title) = &src.facts.original_title {
                offer("und", title, 2, "original_title");
            }
        }
    }
    choices
        .into_iter()
        .min_by_key(|(key, _)| key.clone())
        .map(|(_, value)| value)
}

pub fn combine(
    id: Uuid,
    ids: Claims,
    language: &str,
    sources: &[Input],
) -> Option<(Record, Vec<Link>)> {
    let mut inputs: Vec<_> = sources.iter().collect();
    inputs.sort_by_key(|s| {
        (
            locale_rank(&s.language, language),
            match s.provider.as_str() {
                "tmdb" | "musicbrainz" => 0,
                "tvmaze" => 1,
                _ => 2,
            },
            s.provider.as_str(),
            s.language.as_str(),
            s.external.as_str(),
        )
    });
    let primary = inputs.iter().find(|s| s.facts.detail.is_some())?;
    let mut detail = primary.facts.detail.clone()?;
    let (title, selected) = pick(&inputs, language, false)?;
    let mut evidence = BTreeMap::from([("title".to_owned(), selected)]);
    // Keep every attested former MBID without creating additional owners
    // or changing the canonical ID when another source wins the title.
    if let Some(current) = ids.get("musicbrainz")
        && matches!(
            detail,
            Detail::Artist(_) | Detail::ReleaseGroup(_) | Detail::Release(_) | Detail::Recording(_)
        )
    {
        for input in &inputs {
            if input.provider == "musicbrainz"
                && input.facts.ids.get("musicbrainz") == Some(current)
                && input.external != *current
                && super::music::mbid(&input.external).is_some()
            {
                evidence.insert(
                    format!("ids.musicbrainz.{}", input.external),
                    Evidence {
                        source: input.provider.clone(),
                        language: None,
                        rule: "permanent_redirect".into(),
                    },
                );
            }
        }
    }
    if let Detail::Book(book) | Detail::Audiobook(book) = &detail {
        evidence.insert(
            "detail".into(),
            Evidence {
                source: primary.provider.clone(),
                language: book.language.clone(),
                rule: "reviewed_edition".into(),
            },
        );
    }
    // A verified schedule enriches a primary TMDb series in every language.
    if let Detail::Tv(series) | Detail::Anime(series) = &mut detail
        && let Some(broadcast) = inputs.iter().find_map(|s| match &s.facts.detail {
            Some(Detail::Tv(t) | Detail::Anime(t)) if s.provider == "tvmaze" => {
                t.broadcast.as_ref()
            }
            _ => None,
        })
    {
        series.broadcast = Some(broadcast.clone());
        if series.next_air_date.is_none() {
            series.next_air_date = broadcast.next.as_ref().and_then(|ep| ep.date.clone());
        }
        if series.homepage.is_none() {
            series.homepage.clone_from(&broadcast.official_site);
        }
        evidence.insert(
            "broadcast".into(),
            Evidence {
                source: "tvmaze".into(),
                language: None,
                rule: "original_schedule".into(),
            },
        );
    }
    let overview = pick(&inputs, language, true).map(|(value, rule)| {
        evidence.insert("overview".into(), rule);
        value
    });
    let mut aliases = BTreeSet::new();
    let mut ratings = BTreeMap::new();
    let mut images = BTreeMap::new();

    let mut links = Vec::new();
    let mut included = BTreeMap::new();
    let mut metrics = BTreeMap::new();
    for src in inputs.iter() {
        let f = &src.facts;
        aliases.extend(
            f.aliases
                .iter()
                .chain(f.titles.values())
                .chain(&f.title)
                .chain(&f.original_title)
                .cloned(),
        );
        if *included.entry(&src.provider).or_insert(&src.language) != &src.language {
            continue;
        }
        // Browse pages are ordered by zero-padded offset. A refresh can
        // change the page count. Keep previously verified links available,
        // but advance the cursor only through a contiguous, consistent run.
        const TOTAL: &str = "musicbrainz.release_groups.total";
        const THROUGH: &str = "musicbrainz.release_groups.through";
        if let (Some(total), Some(through)) = (f.metrics.get(TOTAL), f.metrics.get(THROUGH)) {
            let offset = through.saturating_sub(f.links.len() as u64);
            if offset == metrics.get(THROUGH).copied().unwrap_or_default()
                && metrics.get(TOTAL).is_none_or(|n| n == total)
            {
                metrics.extend(f.metrics.clone());
            }
        } else {
            metrics.extend(f.metrics.clone());
        }
        for r in &f.ratings {
            ratings.insert((r.source.clone(), r.system.clone()), r.clone());
        }
        for img in &f.artwork {
            images.entry(img.id.clone()).or_insert_with(|| img.clone());
        }
        for link in &f.links {
            let mut link = link.clone();
            link.source = Some(src.provider.clone());
            links.push(link);
        }
        for (section, present) in [
            ("detail", f.detail.is_some()),
            ("lyrics", f.lyrics.is_some()),
            ("metrics", !f.metrics.is_empty()),
            ("date", f.date.is_some()),
            ("original_title", f.original_title.is_some()),
            ("genres", !f.genres.is_empty()),
            ("ratings", !f.ratings.is_empty()),
            ("artwork", !f.artwork.is_empty()),
            ("links", !f.links.is_empty()),
        ] {
            if present {
                let key = if matches!(section, "ratings" | "artwork" | "links" | "metrics") {
                    format!("{section}.{}", src.provider)
                } else {
                    section.to_owned()
                };
                evidence.entry(key).or_insert_with(|| Evidence {
                    source: src.provider.clone(),
                    language: (src.language != "und").then(|| src.language.clone()),
                    rule: "provider_scope".into(),
                });
            }
        }
    }
    aliases.remove(&title);
    // The artist profile and multiple browse pages can all contain the
    // same release group. Keep one link per verified MBID, with the richer
    // credit data from the dedicated browse response.
    if matches!(detail, Detail::Artist(_))
        && metrics.contains_key("musicbrainz.release_groups.total")
    {
        let mut positions = BTreeMap::<String, usize>::new();
        let mut unique = Vec::<Link>::with_capacity(links.len());
        for link in links {
            if link.relation == "release_group"
                && let Some(target) = &link.target
                && target.kind == "release_group"
                && target.scheme == "musicbrainz"
            {
                if let Some(&pos) = positions.get(&target.value) {
                    if !link.credits.is_empty() {
                        unique[pos] = link;
                    }
                    continue;
                }
                positions.insert(target.value.clone(), unique.len());
            }
            unique.push(link);
        }
        links = unique;
    }
    if matches!(detail, Detail::Artist(_))
        && let Some(src) = inputs
            .iter()
            .find(|s| s.provider == "fanart" && !s.facts.album_covers.is_empty())
    {
        for link in &mut links {
            if link.relation == "release_group"
                && link.image.is_none()
                && let Some(target) = &link.target
                && target.kind == "release_group"
                && target.scheme == "musicbrainz"
                && let Some(cover) = src.facts.album_covers.get(&target.value)
            {
                link.image = Some(cover.path.clone());
                link.image_source = Some(cover.source.clone());
                link.image_likes = cover.likes;
            }
        }
    }
    let mut artwork: Vec<_> = images.into_values().collect();
    artwork.sort_by_key(|img| {
        (
            img.category.clone(),
            std::cmp::Reverse(img.likes),
            locale_rank(img.language.as_deref().unwrap_or("und"), language),
            std::cmp::Reverse(
                u64::from(img.width.unwrap_or(0)) * u64::from(img.height.unwrap_or(0)),
            ),
        )
    });
    let record = Record {
        watch: None,
        id,
        language: language.into(),
        title,
        overview,
        ids,
        detail,
        counts: BTreeMap::new(),
        evidence,
        policy: 1,
        original_title: inputs.iter().find_map(|s| s.facts.original_title.clone()),
        date: inputs.iter().find_map(|s| s.facts.date.clone()),
        genres: inputs
            .iter()
            .find_map(|s| (!s.facts.genres.is_empty()).then(|| s.facts.genres.clone()))
            .unwrap_or_default(),
        aliases: aliases.into_iter().collect(),
        metrics,
        lyrics: inputs.iter().find_map(|s| s.facts.lyrics.clone()),
        ratings: ratings.into_values().collect(),
        artwork,
    };
    Some((record, links))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog::screen, movies::Movie};
    use serde_json::json;

    #[test]
    fn language_and_provider_precedence_are_stable() {
        let raw = json!({
            "id":129, "title":"Spirited Away","original_title":"千と千尋の神隠し",
            "genres":[{"id":16,"name":"Animation"}],"tagline":"Fixture tagline","popularity":0,
            "original_language":"ja","release_date":"2001-07-20","homepage":"https://example.test/",
            "keywords":{"keywords":[{"name":"spirit"}]},"overview":"English",
            "translations":{"translations":[{"iso_639_1":"da","iso_3166_1":"DK","data":{"title":"Chihiro","overview":"Dansk"}}]},
            "videos":{"results":[{"site":"YouTube","key":"trailer","type":"Trailer"}]},
            "recommendations":{"results":[{"id":999,"title":"Fixture"}]},
            "images":{"posters":[{"file_path":"/a","iso_639_1":"ja","width":900,"height":1200},
                {"file_path":"/b","iso_639_1":"da","width":600,"height":800}]}
        });
        let movie: Movie = serde_json::from_value(raw.clone()).unwrap();
        let mut sources = [
            Input {
                provider: "tmdb".into(),
                language: "en-US".into(),
                external: "129".into(),
                facts: screen::movie(&movie, "en-US", &raw),
            },
            Input {
                provider: "omdb".into(),
                language: "und".into(),
                external: "tt0245429".into(),
                facts: screen::omdb(
                    "movie",
                    "tt0245429",
                    &json!({"Response":"True","Type":"movie","imdbID":"tt0245429",
                    "Ratings":[{"Source":"Metacritic","Value":"96/100"}]}),
                )
                .unwrap(),
            },
        ];
        let combined = combine(Uuid::nil(), Claims::new(), "da-DK", &sources).unwrap();
        sources.reverse();
        assert_eq!(
            combined,
            combine(Uuid::nil(), Claims::new(), "da-DK", &sources).unwrap()
        );
        let (r, links) = combined;
        assert_eq!(r.title, "Chihiro");
        assert_eq!(r.original_title.as_deref(), Some("千と千尋の神隠し"));
        assert_eq!(r.overview.as_deref(), Some("Dansk"));
        assert_eq!(r.artwork[0].path, "/b");
        assert_eq!(r.ratings[0].scale, 100.0);
        let Detail::Movie(f) = r.detail else { panic!() };
        assert_eq!(f.animation, Some(true));
        assert_eq!(f.popularity, Some(0.0));
        assert_eq!(f.tagline.as_deref(), Some("Fixture tagline"));
        assert_eq!(f.keywords, ["spirit"]);
        assert_eq!(f.homepage.as_deref(), Some("https://example.test/"));
        assert!(
            links
                .iter()
                .any(|l| l.relation == "video" && l.role.as_deref() == Some("Trailer"))
        );
        assert!(links.iter().any(|l| l.relation == "recommendation"));
    }
}
