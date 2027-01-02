use super::model::*;
use crate::movies::Movie;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "N/A")
        .map(String::from)
}
pub fn number(v: &Value) -> Option<i32> {
    v.as_i64().and_then(|n| i32::try_from(n).ok())
}
pub fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub fn names(v: &Value, field: &str) -> Vec<String> {
    let mut values: Vec<_> = list(v).iter().filter_map(|x| text(&x[field])).collect();
    values.sort();
    values.dedup();
    values
}
pub fn valid_imdb(id: &str, person: bool) -> bool {
    id.strip_prefix(if person { "nm" } else { "tt" })
        .is_some_and(|s| (7..=12).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
}
// Fanart v3.2 mixes decimal strings and JSON numbers. Preserve the
// difference between an unrated image and a genuine count of zero.
fn unsigned(value: &Value) -> Option<u32> {
    match value {
        Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok(),
        _ => value.as_u64()?.try_into().ok(),
    }
}

pub fn image(source: &str, category: &str, path: String, meta: &Value) -> Image {
    let id = hex::encode(Sha256::digest(format!("{source}|{category}|{path}")));
    let thumb = match source {
        "discogs" => text(&meta["uri150"]),
        "tvdb" => text(&meta["thumbnail"]),
        "tvmaze" | "kitsu" | "anilist" | "mal" => text(&meta["medium"]),
        _ => None,
    };
    Image {
        id,
        source: source.into(),
        category: category.into(),
        thumbnail: thumb
            .filter(|s| s.starts_with("https://") && !s.contains(['?', '#']) && s != &path),
        path,
        language: text(&meta["iso_639_1"]),
        width: unsigned(&meta["width"]),
        height: unsigned(&meta["height"]),
        likes: if source == "fanart" {
            unsigned(&meta["likes"])
        } else {
            None
        },
        votes: voted(source, meta).map(|v| v.0),
        score: voted(source, meta).map(|v| v.1),
    }
}

/// The votes for a TMDB picture and their average. It says 0 where nobody voted.
pub(crate) fn voted(source: &str, meta: &Value) -> Option<(u32, f64)> {
    let votes = unsigned(&meta["vote_count"]).filter(|&v| v > 0)?;
    let score = meta["vote_average"]
        .as_f64()
        .filter(|&v| (0.0..=10.0).contains(&v))?;
    (source == "tmdb").then_some((votes, score))
}

pub fn common(v: &Value, lang: &str, person: bool) -> Facts {
    let mut f = Facts {
        title: text(&v["title"]).or_else(|| text(&v["name"])),
        original_title: text(&v["original_title"]).or_else(|| text(&v["original_name"])),
        genres: names(&v["genres"], "name"),
        ..Default::default()
    };
    if let Some(id) = v["id"].as_i64().filter(|n| *n > 0) {
        f.ids.insert("tmdb".into(), id.to_string());
    }
    let ext = &v["external_ids"];
    if let Some(id) = text(&ext["imdb_id"])
        .or_else(|| text(&v["imdb_id"]))
        .filter(|s| valid_imdb(s, person))
    {
        f.ids.insert("imdb".into(), id);
    }
    if let Some(id) = ext["tvdb_id"].as_i64().filter(|n| *n > 0) {
        f.ids.insert("tvdb".into(), id.to_string());
    }
    if let Some(id) = text(&ext["wikidata_id"]) {
        f.ids.insert("wikidata".into(), id);
    }
    let desc = if person { "biography" } else { "overview" };
    if let Some(value) = text(&v[desc]) {
        f.descriptions.insert(lang.into(), value);
    }
    for tr in list(&v["translations"]["translations"]) {
        let Some(mut locale) = text(&tr["iso_639_1"]) else {
            continue;
        };
        if let Some(region) = text(&tr["iso_3166_1"]) {
            locale.push('-');
            locale.push_str(&region);
        }
        let data = &tr["data"];
        if let Some(title) = text(&data["title"]).or_else(|| text(&data["name"])) {
            f.titles.insert(locale.clone(), title);
        }
        if let Some(value) = text(&data[desc]) {
            f.descriptions.entry(locale).or_insert(value);
        }
    }
    for key in ["titles", "results"] {
        f.aliases
            .extend(names(&v["alternative_titles"][key], "title"));
    }
    f.aliases
        .extend(list(&v["also_known_as"]).iter().filter_map(text));
    f.aliases.sort();
    f.aliases.dedup();
    // The lowest vote is half a point. TMDB says 0 where nobody voted.
    if let Some(value) = v["vote_average"].as_f64().filter(|&v| v > 0.0 && v <= 10.0) {
        f.ratings.push(Rating {
            source: "tmdb".into(),
            system: "TMDB".into(),
            value,
            scale: 10.0,
            votes: v["vote_count"].as_u64(),
        });
    }
    for kind in ["poster", "backdrop", "logo", "profile", "still"] {
        for entry in list(&v["images"][format!("{kind}s")]) {
            if let Some(path) = text(&entry["file_path"]) {
                f.artwork.push(image("tmdb", kind, path, entry));
            }
        }
        if let Some(path) = text(&v[format!("{kind}_path")]) {
            f.artwork.push(image("tmdb", kind, path, &Value::Null));
        }
    }
    for (field, relation, target) in [
        ("production_companies", "studio", "company"),
        ("networks", "network", "network"),
        ("created_by", "creator", "person"),
    ] {
        for entry in list(&v[field]) {
            push_link(&mut f, entry, relation, target);
        }
    }
    for field in ["cast", "crew", "guest_stars"] {
        for entry in list(&v["credits"][field]).iter().chain(list(&v[field])) {
            push_link(&mut f, entry, field, "person");
        }
    }
    for (field, relation) in [
        ("recommendations", "recommendation"),
        ("similar", "similar"),
    ] {
        for (index, item) in list(&v[field]["results"]).iter().take(50).enumerate() {
            if item["id"] == v["id"] {
                continue;
            }
            let tv = item["media_type"] == "tv"
                || (!item["media_type"].is_string()
                    && (item.get("first_air_date").is_some() || v.get("first_air_date").is_some()));
            let length = f.links.len();
            let kind = match tv {
                true if anime(item) => "anime",
                true => "tv",
                false => "movie",
            };
            push_link(&mut f, item, relation, kind);
            if let Some(link) = f.links.get_mut(length) {
                link.position = Some(index as i32 + 1)
            }
        }
    }
    for item in list(&v["videos"]["results"]) {
        if let (Some(site), Some(key)) = (text(&item["site"]), text(&item["key"])) {
            f.links.push(Link {
                relation: "video".into(),
                title: text(&item["name"]).unwrap_or_else(|| key.clone()),
                role: text(&item["type"]),
                target: Some(Reference {
                    kind: "video".into(),
                    scheme: site.to_lowercase(),
                    value: key,
                }),
                ..Default::default()
            });
        }
    }
    f
}

/// Whether the row of a series in a list is an anime. TMDB has no genre for it:
/// it is animation (16) that was made in Japanese, Chinese or Korean.
fn anime(row: &Value) -> bool {
    list(&row["genre_ids"])
        .iter()
        .any(|genre| genre.as_i64() == Some(16))
        && matches!(
            row["original_language"].as_str(),
            Some("ja" | "zh" | "cn" | "ko")
        )
}

pub fn push_link(f: &mut Facts, v: &Value, relation: &str, kind: &str) {
    let Some(title) = text(&v["name"]).or_else(|| text(&v["title"])) else {
        return;
    };
    let target = v["id"].as_i64().filter(|n| *n > 0).map(|id| Reference {
        kind: kind.into(),
        scheme: "tmdb".into(),
        value: id.to_string(),
    });
    let link = Link {
        explicit: None,
        release_type: None,
        overview: text(&v["overview"]),
        source: None,
        titles: Claims::new(),
        relation: relation.into(),
        title,
        target,
        entity_id: None,
        external_ids: Claims::new(),
        medium: None,
        track_number: None,
        duration_ms: None,
        credits: vec![],
        placements: vec![],
        role: text(&v["job"]).or_else(|| text(&v["department"])),
        character: text(&v["character"]),
        position: number(&v["order"]),
        score: None,
        recommendation_sources: Vec::new(),
        date: text(&v["release_date"])
            .or_else(|| text(&v["first_air_date"]))
            .or_else(|| text(&v["air_date"])),
        image: text(&v["profile_path"]).or_else(|| text(&v["poster_path"])),
        image_source: None,
        image_likes: None,
        image_thumbnail: None,
    };
    f.links.push(link);
}

pub fn movie(movie: &Movie, lang: &str, v: &Value) -> Facts {
    let mut f = common(v, lang, false);
    f.watch = super::watch::normalize(&v["watch/providers"], "movie", &movie.id.to_string());
    f.date = movie.release_date.clone();
    let mut releases = Vec::new();
    for region in list(&v["release_dates"]["results"]) {
        let Some(code) = text(&region["iso_3166_1"]) else {
            continue;
        };
        for r in list(&region["release_dates"]) {
            releases.push(ReleaseEvent {
                region: code.clone(),
                date: text(&r["release_date"])
                    .map(|s| s.split('T').next().unwrap_or_default().into()),
                certification: text(&r["certification"]),
                format: number(&r["type"]),
            });
        }
    }
    releases.sort();
    releases.dedup();
    push_link(
        &mut f,
        &v["belongs_to_collection"],
        "collection",
        "collection",
    );
    f.detail = Some(Detail::Movie(Film {
        budget: v["budget"].as_u64(),
        revenue: v["revenue"].as_u64(),
        runtime: movie.runtime,
        original_language: text(&v["original_language"]),
        tagline: text(&v["tagline"]),
        status: text(&v["status"]),
        countries: names(&v["production_countries"], "iso_3166_1"),
        languages: names(&v["spoken_languages"], "iso_639_1"),
        keywords: names(&v["keywords"]["keywords"], "name"),
        homepage: text(&v["homepage"]),
        releases,
        popularity: v["popularity"].as_f64(),
        adult: v["adult"].as_bool(),
        animation: v["genres"]
            .is_array()
            .then(|| movie.genres.iter().any(|g| g.id == 16)),
    }));
    f
}

pub fn omdb_type(kind: &str) -> Option<&'static str> {
    match kind {
        "movie" => Some("movie"),
        "tv" | "anime" => Some("series"),
        "episode" | "anime_episode" => Some("episode"),
        _ => None,
    }
}

pub fn omdb(kind: &str, id: &str, v: &Value) -> Option<Facts> {
    if v["imdbID"] != id || v["Response"] != "True" || v["Type"] != omdb_type(kind)? {
        return None;
    }
    let mut f = Facts::default();
    f.ids.insert("imdb".into(), id.into());
    for r in list(&v["Ratings"]) {
        let Some(system) = text(&r["Source"]) else {
            continue;
        };
        let Some(s) = text(&r["Value"]) else {
            continue;
        };
        let Some((num, den)) = s
            .split_once('/')
            .or_else(|| s.strip_suffix('%').map(|n| (n, "100")))
        else {
            continue;
        };
        if let (Ok(value), Ok(scale)) = (num.parse::<f64>(), den.parse::<f64>())
            && scale.is_finite()
            && scale > 0.0
            && (0.0..=scale).contains(&value)
        {
            let votes = if system == "Internet Movie Database" {
                text(&v["imdbVotes"]).and_then(|s| s.replace(',', "").parse().ok())
            } else {
                None
            };
            f.ratings.push(Rating {
                source: "omdb".into(),
                system,
                value,
                scale,
                votes,
            });
        }
    }
    f.ratings.sort_by(|a, b| a.system.cmp(&b.system));
    (!f.ratings.is_empty()).then_some(f)
}

/// Titles in a "Known for" list.
const KNOWN_FOR: usize = 20;

/// How much a credit says about the person, from 0 to 1.
fn credit_weight(entry: &Value, cast: bool, department: &str) -> f64 {
    let acting = department.is_empty() || department == "Acting";
    if cast {
        let tv = entry["media_type"] == "tv";
        let billing = match entry["order"].as_i64() {
            _ if tv => match entry["episode_count"].as_i64().unwrap_or(1) {
                10.. => 1.0,
                3..=9 => 0.6,
                _ => 0.2,
            },
            Some(..=2) | None => 1.0,
            Some(3..=5) => 0.8,
            Some(6..=10) => 0.6,
            Some(_) => 0.4,
        };
        let uncredited = text(&entry["character"])
            .is_some_and(|name| name.to_lowercase().contains("uncredited"));
        billing * if uncredited { 0.3 } else { 1.0 } * if acting { 1.0 } else { 0.35 }
    } else {
        let own = entry["department"].as_str() == Some(department);
        let job = match entry["job"].as_str().unwrap_or_default() {
            "Director" | "Creator" | "Original Music Composer" | "Director of Photography" => 1.0,
            "Writer" | "Screenplay" | "Novel" | "Comic Book" => 0.9,
            "Thanks" => 0.05,
            _ => 0.6,
        };
        job * if own { 1.0 } else { 0.35 }
    }
}

/// A talk show, news or reality appearance, or a part as oneself.
fn appearance(entry: &Value, cast: bool) -> bool {
    let genre = list(&entry["genre_ids"])
        .iter()
        .any(|id| matches!(id.as_i64(), Some(10763 | 10764 | 10767)));
    let character = text(&entry["character"]).unwrap_or_default().to_lowercase();
    genre
        || cast
            && (["self", "himself", "herself", "themselves"]
                .iter()
                .any(|own| {
                    character
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|word| word == *own)
                })
                || character.contains("archive footage"))
}

/// Rank the combined credits once per title: well known titles where the person
/// has a main part or does the work of their own department come first.
fn known_for(f: &mut Facts, v: &Value) {
    let department = text(&v["known_for_department"]).unwrap_or_default();
    let mut best =
        std::collections::BTreeMap::<(&'static str, i64), (bool, f64, bool, &Value)>::new();
    for (key, cast) in [("cast", true), ("crew", false)] {
        for entry in list(&v["combined_credits"][key]) {
            let Some(id) = entry["id"].as_i64().filter(|id| *id > 0) else {
                continue;
            };
            if entry["adult"] == true {
                continue;
            }
            let kind = if entry["media_type"] == "tv" {
                "tv"
            } else {
                "movie"
            };
            let votes = entry["vote_count"].as_f64().unwrap_or_default().max(0.0);
            let popularity = entry["popularity"].as_f64().unwrap_or_default().max(0.0);
            let score = (votes.ln_1p() + 0.2 * popularity.ln_1p())
                * credit_weight(entry, cast, &department);
            let own = appearance(entry, cast);
            let row = best.entry((kind, id)).or_insert((own, score, cast, entry));
            // A real part outranks an appearance in the same title.
            if (row.0 && !own) || (row.0 == own && score > row.1) {
                *row = (own, score, cast, entry);
            }
        }
    }
    // Appearances only fill the list of someone who has little else.
    let parts = best.values().filter(|row| !row.0).count();
    let mut rows: Vec<_> = best
        .into_iter()
        .filter(|(_, row)| !row.0 || parts < 3)
        .collect();
    rows.sort_by(|(a_key, a), (b_key, b)| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a_key.cmp(b_key))
    });
    let mut rank = 0;
    for ((kind, _), (_, score, cast, entry)) in rows.into_iter().take(KNOWN_FOR) {
        let length = f.links.len();
        push_link(f, entry, "known_for", kind);
        if let Some(link) = f.links.get_mut(length) {
            rank += 1;
            link.position = Some(rank);
            link.score = Some((score * 1000.0).round() / 1000.0);
            link.overview = None;
            link.role = if cast { None } else { text(&entry["job"]) };
        }
    }
}

pub fn profile(kind: &str, v: &Value, lang: &str) -> Option<Facts> {
    let mut f = common(v, lang, kind == "person");
    f.title.as_ref()?;
    match kind {
        "person" => {
            f.date = text(&v["birthday"]);
            f.detail = Some(Detail::Person(Person {
                birth_place: text(&v["place_of_birth"]),
                died: text(&v["deathday"]),
                department: text(&v["known_for_department"]),
                homepage: text(&v["homepage"]),
                gender: number(&v["gender"]),
                popularity: v["popularity"].as_f64(),
            }));
            for key in ["cast", "crew"] {
                for entry in list(&v["combined_credits"][key]) {
                    let kind = if entry["media_type"] == "tv" {
                        "tv"
                    } else {
                        "movie"
                    };
                    push_link(&mut f, entry, "filmography", kind);
                }
            }
            known_for(&mut f, v);
        }
        "collection" => {
            f.detail = Some(Detail::Collection);
            for item in list(&v["parts"]) {
                push_link(&mut f, item, "member", "movie");
            }
        }
        _ => return None,
    }
    Some(f)
}

pub fn fanart(key: &crate::movies::SourceKey, v: &Value) -> Option<Facts> {
    let (scheme, field) = match key.kind.as_str() {
        "movie" => ("tmdb", "tmdb_id"),
        "tv" | "anime" => ("tvdb", "thetvdb_id"),
        "artist" => ("musicbrainz", "mbid_id"),
        _ => return None,
    };
    let id = text(&v[field]).or_else(|| v[field].as_i64().map(|n| n.to_string()))?;
    if id != key.external {
        return None;
    }
    let mut f = Facts::default();
    f.ids.insert(scheme.into(), id);
    for (category, entries) in v.as_object()? {
        if category == "albums" {
            continue;
        }
        for item in list(entries) {
            let Some(path) = text(&item["url"]).filter(|s| s.starts_with("https://")) else {
                continue;
            };
            let mut item_image = image("fanart", category, path, item);
            item_image.language = text(&item["lang"]).filter(|l| l != "00");
            f.artwork.push(item_image);
        }
    }
    if key.kind == "artist" {
        // An artist response can consist entirely of album art. Store the
        // mapping for this artist, without creating or fetching albums.
        let mut budget = 2500usize;
        for album in list(&v["albums"]) {
            let Some(group) = album["release_group_id"]
                .as_str()
                .and_then(super::music::mbid)
            else {
                continue;
            };
            for entry in list(&album["albumcover"]) {
                budget = budget.checked_sub(1)?;
                let Some(url) = entry["url"].as_str().filter(|s| {
                    s.starts_with("https://assets.fanart.tv/") && !s.contains(['?', '#'])
                }) else {
                    continue;
                };
                let cover = image("fanart", "cover", url.to_owned(), entry);
                f.album_covers
                    .entry(group.clone())
                    .and_modify(|saved| {
                        // Same cover list in a different order must be a no-op.
                        if cover.likes > saved.likes
                            || (cover.likes == saved.likes && cover.path < saved.path)
                        {
                            *saved = cover.clone()
                        }
                    })
                    .or_insert(cover);
            }
        }
    }
    // Keep source revisions independent of upstream ordering. Prefer the
    // most upvoted observation if the provider repeats an image URL.
    f.artwork
        .sort_by(|a, b| a.id.cmp(&b.id).then(b.likes.cmp(&a.likes)));
    f.artwork.dedup_by(|a, b| a.id == b.id);
    (!f.artwork.is_empty() || !f.album_covers.is_empty()).then_some(f)
}
