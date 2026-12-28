use super::{
    model::*,
    screen::{self, image, list, names, number, push_link, text},
};
use crate::movies::SourceKey;
use serde_json::Value;

pub fn parent_path(external: &str, episode: bool) -> Option<(String, i32, Option<i32>)> {
    let mut parts = external.split('/');
    let root = parts.next()?;
    if !super::lookup::positive(root) {
        return None;
    }
    let s = parts.next()?;
    let season = s.parse::<i32>().ok()?;
    if season < 0 || s != season.to_string() {
        return None;
    }
    let ep = if episode {
        let n = parts.next()?;
        if !super::lookup::positive(n) {
            return None;
        }
        Some(n.parse().ok()?)
    } else {
        None
    };
    if parts.next().is_some() {
        return None;
    }
    Some((root.into(), season, ep))
}

pub fn tmdb_path(key: &SourceKey) -> Option<(String, &'static str)> {
    let id = &key.external;
    let (path, append) = match key.kind.as_str() {
        "movie" => (
            format!("movie/{id}"),
            "external_ids,credits,images,release_dates,keywords,videos,recommendations,similar,alternative_titles,translations,watch/providers",
        ),
        "person" => (
            format!("person/{id}"),
            "external_ids,images,combined_credits,translations",
        ),
        "collection" => (format!("collection/{id}"), "images,translations"),
        "tv" | "anime" => (
            format!("tv/{id}"),
            "external_ids,aggregate_credits,images,content_ratings,keywords,videos,recommendations,similar,alternative_titles,translations,watch/providers",
        ),
        "season" | "anime_season" | "episode" | "anime_episode" => {
            let (root, s, ep) = parent_path(id, key.kind.ends_with("episode"))?;
            let path = format!("tv/{root}/season/{s}");
            (
                ep.map_or_else(|| path.clone(), |n| format!("{path}/episode/{n}")),
                if ep.is_some() {
                    "external_ids,credits,images,videos,translations"
                } else {
                    "external_ids,credits,images,videos,translations,watch/providers"
                },
            )
        }
        _ => return None,
    };
    Some((path, append))
}

pub(super) fn strings(v: &Value) -> Vec<String> {
    let mut values: Vec<_> = list(v).iter().filter_map(text).collect();
    values.sort();
    values.dedup();
    values
}

// Aggregate credits produce a link per role, including repeat guest appearances.
// Keep the expansion guard and the final provider validation in agreement.
pub(crate) fn link_limit(key: &SourceKey) -> usize {
    match (key.provider.as_str(), key.kind.as_str()) {
        ("tmdb", "tv" | "anime") => 50_000,
        _ => 10_000,
    }
}

pub fn tmdb(key: &SourceKey, v: &Value) -> Option<Facts> {
    let anime = key.kind.starts_with("anime");
    let mut f = screen::common(v, &key.language, false);
    if anime {
        for link in &mut f.links {
            if matches!(link.relation.as_str(), "similar" | "recommendation")
                && let Some(target) = &mut link.target
                && target.kind == "tv"
            {
                target.kind = "anime".into();
            }
        }
    }
    f.title.as_ref()?;
    let tmdb = f.ids.get("tmdb")?.clone();
    if matches!(key.kind.as_str(), "tv" | "anime") {
        if tmdb != key.external {
            return None;
        }
        f.watch = super::watch::normalize(&v["watch/providers"], "tv", &tmdb);
        f.date = text(&v["first_air_date"]);
        let mut runtimes: Vec<_> = list(&v["episode_run_time"])
            .iter()
            .filter_map(number)
            .collect();
        runtimes.sort();
        runtimes.dedup();
        let data = Series {
            original_language: text(&v["original_language"]),
            status: text(&v["status"]),
            format: text(&v["type"]),
            in_production: v["in_production"].as_bool(),
            last_air_date: text(&v["last_air_date"]),
            seasons: number(&v["number_of_seasons"]),
            season_order: Vec::new(),
            episodes: number(&v["number_of_episodes"]),
            runtimes,
            languages: strings(&v["languages"]),
            countries: strings(&v["origin_country"]),
            keywords: names(&v["keywords"]["results"], "name"),
            homepage: text(&v["homepage"]),
            certifications: list(&v["content_ratings"]["results"])
                .iter()
                .filter_map(|r| Some((text(&r["iso_3166_1"])?, text(&r["rating"])?)))
                .collect(),
            next_air_date: text(&v["next_episode_to_air"]["air_date"]),
            broadcast: None,
        };
        f.detail = Some(if anime {
            Detail::Anime(data)
        } else {
            Detail::Tv(data)
        });
        for season in list(&v["seasons"]) {
            let Some(n) = number(&season["season_number"]).filter(|n| *n >= 0) else {
                continue;
            };
            f.links.push(Link {
                relation: "season".into(),
                title: text(&season["name"]).unwrap_or_else(|| format!("Season {n}")),
                date: text(&season["air_date"]),
                image: text(&season["poster_path"]),
                overview: text(&season["overview"]),
                position: Some(n),
                target: Some(Reference {
                    kind: if anime { "anime_season" } else { "season" }.into(),
                    scheme: "tmdb_order".into(),
                    value: format!("{tmdb}/{n}"),
                }),
                ..Default::default()
            });
        }
    } else {
        let (root, s, episode) = parent_path(&key.external, key.kind.ends_with("episode"))?;
        if number(&v["season_number"]) != Some(s)
            || v["show_id"]
                .as_i64()
                .is_some_and(|id| id.to_string() != root)
        {
            return None;
        }
        f.ids.insert("tmdb_order".into(), key.external.clone());
        f.date = text(&v["air_date"]);
        if let Some(ep) = episode {
            if number(&v["episode_number"]) != Some(ep) {
                return None;
            }
            let data = Episode {
                series_id: root,
                season: s,
                episode: ep,
                category: text(&v["episode_type"]),
                production_code: text(&v["production_code"]),
                runtime: number(&v["runtime"]),
            };
            f.detail = Some(if anime {
                Detail::AnimeEpisode(data)
            } else {
                Detail::Episode(data)
            });
        } else {
            f.watch = super::watch::normalize_season(&v["watch/providers"], &root, &tmdb);
            for row in list(&v["episodes"]) {
                let Some(n) = number(&row["episode_number"]).filter(|n| *n > 0) else {
                    continue;
                };
                if number(&row["season_number"]) != Some(s) {
                    continue;
                }
                f.links.push(Link {
                    relation: "episode".into(),
                    position: Some(n),
                    date: text(&row["air_date"]),
                    title: text(&row["name"]).unwrap_or_else(|| format!("Episode {n}")),
                    image: text(&row["still_path"]),
                    overview: text(&row["overview"]),
                    duration_ms: number(&row["runtime"]).map(|n| i64::from(n) * 60_000),
                    target: Some(Reference {
                        kind: if anime { "anime_episode" } else { "episode" }.into(),
                        scheme: "tmdb_order".into(),
                        value: format!("{root}/{s}/{n}"),
                    }),
                    ..Default::default()
                });
            }
            let data = Season {
                anidb_entry: None,
                series_id: root,
                number: s,
                episode_count: number(&v["episode_count"]).or_else(|| {
                    v["episodes"]
                        .as_array()
                        .and_then(|a| a.len().try_into().ok())
                }),
            };
            f.detail = Some(if anime {
                Detail::AnimeSeason(data)
            } else {
                Detail::Season(data)
            });
        }
    }
    let limit = link_limit(key);
    'credits: for (group, roles, field) in [("cast", "roles", "character"), ("crew", "jobs", "job")]
    {
        for p in list(&v["aggregate_credits"][group]) {
            for r in list(&p[roles]) {
                // Cloning a full cast member for each role would copy the roles array quadratically.
                if f.links.len() >= limit {
                    // Keep the series and all season links if optional credits overflow.
                    tracing::warn!(limit, "truncated oversized TMDb aggregate credits");
                    break 'credits;
                }
                let mut row = serde_json::json!({"id":p["id"],"name":p["name"],"order":p["order"],
                    "department":p["department"],"profile_path":p["profile_path"]});
                row[field] = r[field].clone();
                push_link(&mut f, &row, group, "person");
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    f.links.retain(|l| {
        !matches!(l.relation.as_str(), "cast" | "crew" | "guest_stars")
            || seen.insert((
                l.relation.clone(),
                l.target.clone(),
                l.title.clone(),
                l.role.clone(),
                l.character.clone(),
            ))
    });
    Some(f)
}

pub fn tvdb(key: &SourceKey, data: &Value) -> Option<Facts> {
    if super::translations::is_page(&key.external) {
        return super::translations::parse(key, data);
    }
    let v = &data["data"];
    if v["id"].as_i64()?.to_string() != key.external {
        return None;
    }
    if matches!(key.kind.as_str(), "episode" | "anime_episode") {
        return super::tvdb::episode(v, key.kind == "anime_episode");
    }
    if matches!(key.kind.as_str(), "season" | "anime_season") {
        return super::tvdb::season(v, key.kind == "anime_season");
    }
    let mut f = Facts {
        title: Some(text(&v["name"])?),
        aliases: names(&v["aliases"], "name"),
        genres: names(&v["genres"], "name"),
        date: text(&v["firstAired"]).or_else(|| text(&v["birth"])),
        ..Default::default()
    };
    f.ids.insert("tvdb".into(), key.external.clone());
    for r in list(&v["remoteIds"]) {
        let (Some(source), Some(id)) = (text(&r["sourceName"]), text(&r["id"])) else {
            continue;
        };
        match source.as_str() {
            "IMDB" | "IMDb" if screen::valid_imdb(&id, key.kind == "person") => {
                f.ids.insert("imdb".into(), id);
            }
            "TheMovieDB.com" | "TheMovieDB" if super::lookup::positive(&id) => {
                // People type these by hand. 9217 beside 92172 is the same
                // number without its end, and belongs to another title.
                let cut = f
                    .ids
                    .get("tmdb")
                    .is_some_and(|known| known.starts_with(&id));
                if !cut {
                    f.ids.insert("tmdb".into(), id);
                }
            }
            _ => {}
        }
    }
    for art in list(&v["artworks"]) {
        if let Some(path) = text(&art["image"]) {
            f.artwork.push(image("tvdb", "artwork", path, art));
        }
    }
    for ep in list(&v["episodes"]) {
        let (Some(season), Some(n)) = (number(&ep["seasonNumber"]), number(&ep["number"])) else {
            continue;
        };
        if let Some(link) =
            super::tvdb::placement(ep, &key.external, season, n, key.kind == "anime")
        {
            f.links.push(link);
        }
    }
    let series = Series {
        status: text(&v["status"]["name"]),
        original_language: text(&v["originalLanguage"]),
        last_air_date: text(&v["lastAired"]),
        ..Default::default()
    };
    f.detail = Some(match key.kind.as_str() {
        "movie" => Detail::Movie(Film {
            runtime: number(&v["runtime"]),
            status: series.status,
            ..Default::default()
        }),
        "tv" => Detail::Tv(series),
        "anime" => Detail::Anime(series),
        "person" => Detail::Person(Person {
            birth_place: text(&v["birthPlace"]),
            died: text(&v["death"]),
            department: text(&v["primaryType"]),
            gender: number(&v["gender"]),
            homepage: None,
            popularity: None,
        }),
        _ => return None,
    });
    Some(f)
}
