//! schema.org descriptions of catalogue pages, for search engines. Scores from
//! IMDb, TMDB and other sites stay on the page only: Google's review snippet
//! rules forbid aggregating ratings from other websites.
use super::ui;
use crate::catalog::model::{Detail, Record};
use serde_json::{Map, Value, json};

/// A record and the trail of pages above it.
pub(super) fn record(
    r: &Record,
    kind: &str,
    path: &str,
    image: Option<&str>,
    crumbs: &[(String, String)],
) -> Value {
    let url = ui::public(path);
    let mut item = Map::new();
    item.insert("@type".into(), kind_type(r, kind).into());
    item.insert("@id".into(), url.clone().into());
    item.insert("url".into(), url.into());
    item.insert("name".into(), r.title.clone().into());
    if let Some(original) = r.original_title.as_ref().filter(|o| **o != r.title) {
        item.insert("alternateName".into(), original.clone().into());
    }
    if let Some(overview) = r
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        item.insert("description".into(), overview.into());
    }
    if let Some(image) = image {
        item.insert("image".into(), ui::public(image).into());
    }
    if !r.genres.is_empty() {
        item.insert("genre".into(), r.genres.clone().into());
    }
    if let Some(date) = r.date.as_deref().filter(|d| !d.is_empty()) {
        let key = match kind {
            "tv" | "anime" => "startDate",
            "person" => "birthDate",
            "artist" => "foundingDate",
            _ => "datePublished",
        };
        item.insert(key.into(), date.into());
    }
    match &r.detail {
        Detail::Movie(film) => {
            if let Some(minutes) = film.runtime.filter(|m| *m > 0) {
                item.insert("duration".into(), format!("PT{minutes}M").into());
            }
        }
        Detail::Tv(series) | Detail::Anime(series) => {
            if let Some(n) = series.seasons.filter(|n| *n > 0) {
                item.insert("numberOfSeasons".into(), n.into());
            }
            if let Some(n) = series.episodes.filter(|n| *n > 0) {
                item.insert("numberOfEpisodes".into(), n.into());
            }
        }
        Detail::Season(season) | Detail::AnimeSeason(season) => {
            item.insert("seasonNumber".into(), season.number.into());
            if let Some(n) = season.episode_count.filter(|n| *n > 0) {
                item.insert("numberOfEpisodes".into(), n.into());
            }
        }
        Detail::Episode(episode) | Detail::AnimeEpisode(episode) => {
            item.insert("episodeNumber".into(), episode.episode.into());
            if let Some(minutes) = episode.runtime.filter(|m| *m > 0) {
                item.insert("duration".into(), format!("PT{minutes}M").into());
            }
        }
        Detail::Person(person) => {
            if let Some(died) = &person.died {
                item.insert("deathDate".into(), died.clone().into());
            }
            if let Some(job) = &person.department {
                item.insert("jobTitle".into(), job.clone().into());
            }
        }
        Detail::Release(release) => {
            let tracks: i32 = release.media.iter().filter_map(|m| m.track_count).sum();
            if tracks > 0 {
                item.insert("numTracks".into(), tracks.into());
            }
        }
        Detail::Recording(recording) => {
            if let Some(ms) = recording.duration_ms.filter(|ms| *ms > 0) {
                item.insert("duration".into(), duration(ms).into());
            }
            if let Some(isrc) = recording.isrcs.first() {
                item.insert("isrcCode".into(), isrc.clone().into());
            }
        }
        _ => {}
    }
    // The series a season or episode belongs to is the top of its trail.
    if matches!(
        kind,
        "season" | "anime_season" | "episode" | "anime_episode"
    ) && let Some((name, path)) = crumbs.get(2)
    {
        item.insert(
            "partOfSeries".into(),
            json!({"@type": "TVSeries", "name": name, "url": ui::public(path)}),
        );
    }
    let same = same_as(r, kind);
    if !same.is_empty() {
        item.insert("sameAs".into(), same.into());
    }
    let mut graph = vec![Value::Object(item)];
    if crumbs.len() > 1 {
        graph.push(breadcrumbs(crumbs));
    }
    json!({"@context": "https://schema.org", "@graph": graph})
}

/// What a song page adds: who performs it, the album it is on and where else
/// to hear it. Providers often know these before MusicBrainz does.
pub(super) fn song(data: &mut Value, s: &super::song::Song) {
    let Some(item) = data["@graph"][0].as_object_mut() else {
        return;
    };
    let artists: Vec<_> = s
        .artists
        .iter()
        .map(|(name, id)| match id {
            Some(id) => json!({"@type": "MusicGroup", "name": name, "url": ui::public(&format!("/catalog/{id}"))}),
            None => json!({"@type": "MusicGroup", "name": name}),
        })
        .collect();
    if !artists.is_empty() {
        item.insert("byArtist".into(), artists.into());
    }
    if let Some((id, name)) = &s.album {
        item.insert(
            "inAlbum".into(),
            json!({"@type": "MusicAlbum", "name": name, "url": ui::public(&format!("/catalog/{id}"))}),
        );
    }
    if let Some(ms) = s.duration_ms.filter(|ms| *ms > 0) {
        item.entry("duration")
            .or_insert_with(|| duration(ms).into());
    }
    if let Some(isrc) = s.isrcs.first() {
        item.entry("isrcCode")
            .or_insert_with(|| isrc.clone().into());
    }
    if !s.elsewhere.is_empty() {
        let same = item
            .entry("sameAs")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(same) = same.as_array_mut() {
            for url in &s.elsewhere {
                let url = Value::from(url.as_str());
                if !same.contains(&url) {
                    same.push(url);
                }
            }
        }
    }
}

/// A list page: its own name and the records it shows first.
pub(super) fn list(name: &str, path: &str, items: &[(String, String)]) -> Value {
    json!({
        "@context": "https://schema.org",
        "@type": "CollectionPage",
        "name": name,
        "url": ui::public(path),
        "mainEntity": {
            "@type": "ItemList",
            "itemListElement": items.iter().enumerate().map(|(i, (name, path))| json!({
                "@type": "ListItem",
                "position": i + 1,
                "name": name,
                "url": ui::public(path),
            })).collect::<Vec<_>>(),
        },
    })
}

/// The site itself, for the landing page.
pub(super) fn site() -> Value {
    json!({
        "@context": "https://schema.org",
        "@graph": [
            {
                "@type": "WebSite",
                "name": "Heya",
                "url": ui::public("/"),
                "potentialAction": {
                    "@type": "SearchAction",
                    "target": format!("{}?q={{query}}", ui::public("/catalog")),
                    "query-input": "required name=query",
                },
            },
            {
                "@type": "Organization",
                "name": "Heya",
                "url": ui::public("/"),
                "logo": ui::public("/mark.svg"),
            },
        ],
    })
}

fn breadcrumbs(crumbs: &[(String, String)]) -> Value {
    json!({
        "@type": "BreadcrumbList",
        "itemListElement": crumbs.iter().enumerate().map(|(i, (name, path))| json!({
            "@type": "ListItem",
            "position": i + 1,
            "name": name,
            "item": ui::public(path),
        })).collect::<Vec<_>>(),
    })
}

fn kind_type(r: &Record, kind: &str) -> &'static str {
    match kind {
        "movie" => "Movie",
        "collection" => "MovieSeries",
        "tv" | "anime" => "TVSeries",
        "season" | "anime_season" => "TVSeason",
        "episode" | "anime_episode" => "TVEpisode",
        "person" => "Person",
        "artist" => match &r.detail {
            Detail::Artist(a) if a.category.as_deref() == Some("Person") => "Person",
            _ => "MusicGroup",
        },
        "release_group" => "MusicAlbum",
        "release" => "MusicRelease",
        "recording" => "MusicRecording",
        "work" => "MusicComposition",
        "book" => "Book",
        "audiobook" => "Audiobook",
        _ => "CreativeWork",
    }
}

/// ISO 8601 for a length in milliseconds, such as PT3M25S.
fn duration(ms: i64) -> String {
    let seconds = (ms + 500) / 1000;
    format!("PT{}M{}S", seconds / 60, seconds % 60)
}

/// The same record on other sites, from exact identifiers only.
fn same_as(r: &Record, kind: &str) -> Vec<String> {
    let id = |scheme: &str| r.ids.get(scheme).map(String::as_str);
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    let mut urls = Vec::new();
    if let Some(v) = id("imdb") {
        if v.starts_with("tt") && digits(&v[2..]) {
            urls.push(format!("https://www.imdb.com/title/{v}/"));
        } else if v.starts_with("nm") && digits(&v[2..]) {
            urls.push(format!("https://www.imdb.com/name/{v}/"));
        }
    }
    let tmdb = match kind {
        "movie" => Some("movie"),
        "tv" | "anime" => Some("tv"),
        "person" => Some("person"),
        "collection" => Some("collection"),
        _ => None,
    };
    if let (Some(page), Some(v)) = (tmdb, id("tmdb"))
        && digits(v)
    {
        urls.push(format!("https://www.themoviedb.org/{page}/{v}"));
    }
    let brainz = match kind {
        "artist" => Some("artist"),
        "release_group" => Some("release-group"),
        "release" => Some("release"),
        "recording" => Some("recording"),
        "work" => Some("work"),
        _ => None,
    };
    if let (Some(page), Some(v)) = (brainz, id("musicbrainz"))
        && v.parse::<uuid::Uuid>().is_ok()
    {
        urls.push(format!("https://musicbrainz.org/{page}/{v}"));
    }
    if let Some(v) = id("wikidata")
        && v.starts_with('Q')
        && digits(&v[1..])
    {
        urls.push(format!("https://www.wikidata.org/wiki/{v}"));
    }
    if kind == "anime" {
        if let Some(v) = id("anilist").filter(|v| digits(v)) {
            urls.push(format!("https://anilist.co/anime/{v}"));
        }
        if let Some(v) = id("mal").filter(|v| digits(v)) {
            urls.push(format!("https://myanimelist.net/anime/{v}"));
        }
    }
    urls.extend(
        super::outlets::from_ids(kind, &r.ids)
            .into_iter()
            .map(String::from),
    );
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_read_as_iso_durations() {
        assert_eq!(duration(205_400), "PT3M25S");
        assert_eq!(duration(59_600), "PT1M0S");
    }

    #[test]
    fn lists_number_their_items_from_one() {
        let data = list(
            "Comedy",
            "/genres/Comedy",
            &[("Spirited Away".into(), "/catalog/a".into())],
        );
        let item = &data["mainEntity"]["itemListElement"][0];
        assert_eq!(item["position"], 1);
        assert!(item["url"].as_str().unwrap().ends_with("/catalog/a"));
    }
}
