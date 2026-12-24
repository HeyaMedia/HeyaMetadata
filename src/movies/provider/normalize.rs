use super::{Movie, Outcome, Payload, SourceKey};
use crate::catalog::{extras, screen};

// AniDB transports an application error in an otherwise successful HTTP
// response. Only the root envelope has this meaning.
fn anidb_error(body: &[u8]) -> Option<Outcome> {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_reader(body);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "error" => break,
            Ok(Event::Decl(_) | Event::Comment(_) | Event::Text(_) | Event::PI(_)) => continue,
            _ => return None,
        }
    }
    #[derive(serde::Deserialize)]
    struct Error {
        #[serde(rename = "$text", default)]
        text: String,
    }
    let Ok(error) = quick_xml::de::from_reader::<_, Error>(body) else {
        return Some(Outcome::invalid("unreadable AniDB error"));
    };
    let message = error.text.to_ascii_lowercase();
    Some(if message.contains("banned") {
        Outcome::Banned("anidb_banned")
    } else if message.contains("not found") || message.contains("no such anime") {
        Outcome::Missing
    } else if message.contains("client")
        && (message.contains("invalid") || message.contains("disabled"))
    {
        Outcome::Unauthorized
    } else {
        Outcome::invalid("unrecognised AniDB error")
    })
}

pub(super) fn parse(body: &[u8], key: &SourceKey) -> Outcome {
    if matches!(key.provider.as_str(), "anidb" | "mal" | "kitsu" | "anilist") {
        if key.provider == "anidb"
            && let Some(error) = anidb_error(body)
        {
            return error;
        }
        return crate::catalog::anime_sources::parse(key, body)
            .filter(|f| f.links.len() <= 10000)
            .map_or(Outcome::invalid("anime record did not parse"), |facts| {
                Outcome::Found(Box::new(Payload { movie: None, facts }))
            });
    }
    let Ok(data) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Outcome::invalid("answer is not JSON");
    };
    if key.external.ends_with("/similar") && (key.provider != "lastfm" || data["error"].is_null()) {
        let items = match key.provider.as_str() {
            "listenbrainz" | "trakt" => &data,
            "apple_music" => &data["data"],
            "lastfm" if key.kind == "artist" => &data["similarartists"]["artist"],
            "lastfm" => &data["similartracks"]["track"],
            _ => return Outcome::invalid("similar list from an unsupported provider"),
        };
        if items.as_array().is_some_and(Vec::is_empty) {
            return Outcome::Missing;
        }
        let Some(facts) = crate::catalog::suggestions::parse(key, &data) else {
            return Outcome::invalid("similar list did not parse");
        };
        return Outcome::Found(Box::new(Payload { movie: None, facts }));
    }
    // Bound arrays before expanding nested provider credits into typed references.
    if data.as_object().is_none()
        || data.as_object().is_some_and(|obj| {
            obj.values()
                .filter_map(|v| v.as_array())
                .any(|items| items.len() > 10000)
        })
    {
        return Outcome::invalid("answer is not an object, or has an oversized list");
    }
    if key.provider == "musicbrainz" && key.kind == "artist_url" {
        if data["resource"] != key.external {
            return Outcome::invalid("artist URL answer names another resource");
        }
        let Some(relations) = data["relations"].as_array() else {
            return Outcome::invalid("artist URL answer has no relations");
        };
        let mut artists = std::collections::BTreeMap::new();
        for relation in relations {
            let a = &relation["artist"];
            if let Some(id) = a["id"].as_str().and_then(crate::catalog::music::mbid) {
                artists.insert(id, a["name"].as_str().unwrap_or("").to_string());
            }
        }
        if artists.len() != 1 {
            return Outcome::Missing;
        }
        let (id, title) = artists.pop_first().unwrap();
        return Outcome::Results(vec![crate::catalog::candidates::Choice {
            kind: "artist".into(),
            ids: [("musicbrainz".into(), id)].into(),
            title,
            date: None,
            recording: None,
            artist: None,
            duration_ms: None,
            store: None,
            barcode: None,
            bind: false,
        }]);
    }
    if key.provider == "deezer" && data["error"]["code"] == 4 {
        return Outcome::Limited(60);
    }
    // Deezer has no record under this ID, and says so with a successful status.
    if key.provider == "deezer" && data["error"]["code"] == 800 && !key.kind.starts_with("search_")
    {
        return Outcome::Missing;
    }
    if let Some(kind) = key.kind.strip_prefix("search_") {
        let items = if matches!(key.provider.as_str(), "deezer" | "apple") {
            crate::catalog::store_search::parse(key, &data)
        } else if crate::catalog::store_search::judged(key) {
            crate::catalog::store_search::parse_musicbrainz(key, &data)
        } else if key.provider == "acoustid" {
            if super::music::acoustid_refused(&data) {
                return Outcome::Unauthorized;
            }
            crate::catalog::fingerprint::parse(&data)
        } else if key.provider == "musicbrainz" {
            crate::catalog::candidates::music(kind, &data)
        } else {
            crate::catalog::candidates::parse_tmdb(kind, &data)
        };
        return items.map_or(
            Outcome::invalid("search results did not parse"),
            Outcome::Results,
        );
    }
    if key.provider == "tmdb" && key.external.ends_with("/watch/providers") {
        return crate::catalog::watch::Address::parse(key)
            .and_then(|a| a.facts(&data))
            .map_or(Outcome::invalid("watch providers did not parse"), |facts| {
                Outcome::Found(Box::new(Payload { movie: None, facts }))
            });
    }
    if key.legacy() {
        let Ok(mut movie) = serde_json::from_value::<Movie>(data.clone()) else {
            return Outcome::invalid("movie record did not parse");
        };
        if movie.id.to_string() != key.external
            || movie.title.trim().is_empty()
            || movie.title.len() > 2048
        {
            return Outcome::invalid("movie record has another ID or no usable title");
        }
        movie.release_date = movie.release_date.filter(|d| !d.is_empty());
        movie.genres.sort_by_key(|g| g.id);
        let facts = screen::movie(&movie, &key.language, &data);
        if facts.links.len() > 10000 || facts.artwork.len() > 2500 {
            return Outcome::invalid("movie record has too many links or images");
        }
        return Outcome::Found(Box::new(Payload {
            movie: Some(movie),
            facts,
        }));
    }
    if key.provider == "omdb" && data["Response"] == "False" {
        return match data["Error"].as_str() {
            Some("Movie not found!") => Outcome::Missing,
            Some("Invalid API key!") => Outcome::Unauthorized,
            Some("Request limit reached!") => Outcome::Banned("provider_quota"),
            // OMDb's answer for an episode that it lists but holds no data for.
            Some("Error getting data.") => Outcome::Missing,
            error => Outcome::invalid(format!(
                "OMDb error: {}",
                error
                    .unwrap_or("none given")
                    .chars()
                    .take(80)
                    .collect::<String>()
            )),
        };
    }
    // The IMDb ID names another kind of title, such as the series of an
    // episode. OMDb has nothing for the one that was asked for.
    if key.provider == "omdb"
        && data["Response"] == "True"
        && data["imdbID"] == key.external
        && screen::omdb_type(&key.kind).is_some_and(|expected| data["Type"] != expected)
    {
        return Outcome::Missing;
    }
    // An identified title may have no reviews yet. Cache the absence of
    // ratings briefly so a later request can pick them up after release.
    if key.provider == "omdb"
        && data["Response"] == "True"
        && screen::omdb_type(&key.kind).is_some_and(|expected| data["Type"] == expected)
        && data["imdbID"] == key.external
        && data["Ratings"].as_array().is_some_and(Vec::is_empty)
    {
        return Outcome::Missing;
    }
    if key.provider == "lastfm"
        && let Some(code) = data["error"].as_i64()
    {
        return match code {
            6 => Outcome::Missing,
            10 | 26 => Outcome::Unauthorized,
            11 | 16 => Outcome::Transient,
            29 => Outcome::Limited(300),
            _ => Outcome::invalid("unrecognised Last.fm error"),
        };
    }
    if key.provider == "apple"
        && data["resultCount"] == 0
        && data["results"].as_array().is_some_and(Vec::is_empty)
        && data["errorMessage"].is_null()
        && data["error"].is_null()
    {
        return Outcome::Missing;
    }
    if key.provider == "deezer"
        && key.kind == "artist"
        && key.external.contains('/')
        && data["error"].is_null()
        && data["data"].as_array().is_some_and(Vec::is_empty)
    {
        return Outcome::Missing;
    }
    if key.provider == "deezer" && key.kind == "album_preview" {
        return crate::movies::clips::parse(&key.external, &data);
    }
    if key.provider == "thexem"
        && data["result"] == "failure"
        && data["data"].as_array().is_some_and(Vec::is_empty)
        && data["message"] == format!("no show with the tvdb_id {} found", key.external)
    {
        return Outcome::Missing;
    }
    // TheXEM knows the show but maps none of its numbers.
    if key.provider == "thexem"
        && data["result"] == "failure"
        && data["data"].as_array().is_some_and(Vec::is_empty)
        && data["message"] == "no single connection"
    {
        return Outcome::Missing;
    }
    // Deezer replaced this album. The requested ID has no record any more.
    if key.provider == "deezer"
        && key.kind == "release"
        && data["id"]
            .as_u64()
            .is_some_and(|id| id.to_string() != key.external)
    {
        return Outcome::Missing;
    }
    // Last.fm may resolve an MBID to a namesake, even for an ID-only
    // request. This is a conflicting identity, not a transient parse error.
    if key.provider == "lastfm"
        && let Some(id) = data["artist"]["mbid"]
            .as_str()
            .and_then(crate::catalog::music::mbid)
        && id != key.external
    {
        return Outcome::IdentityConflict;
    }
    let facts = match key.provider.as_str() {
        "spotify" => crate::catalog::optional::spotify(key, &data),
        "tidal" => crate::catalog::optional::tidal(key, &data),
        "openopus" => crate::catalog::optional::openopus(key, &data),
        "wikidata" => crate::catalog::optional::wikidata(key, &data),
        "musicbrainz" => crate::catalog::music::normalize(key, &data),
        "apple" | "deezer" | "lastfm" | "discogs" => extras::parse(key, &data),
        "coverart" => crate::catalog::music::covers(key, &data),
        "thexem" => crate::catalog::anime::xem(&key.external, &data),
        "tvmaze" => crate::catalog::tvmaze::detail(key, &data),
        "tvdb" => crate::catalog::episodic::tvdb(key, &data),
        "fanart" => screen::fanart(key, &data),
        "tmdb"
            if matches!(
                key.kind.as_str(),
                "tv" | "anime" | "anime_season" | "anime_episode" | "season" | "episode"
            ) =>
        {
            crate::catalog::episodic::tmdb(key, &data)
        }
        "tmdb"
            if data["id"]
                .as_i64()
                .is_some_and(|id| id.to_string() == key.external) =>
        {
            screen::profile(&key.kind, &data, &key.language)
        }
        "omdb" => screen::omdb(&key.kind, &key.external, &data),
        _ => None,
    };
    match facts {
        Some(facts)
            if facts.links.len() <= crate::catalog::episodic::link_limit(key)
                && facts.artwork.len() + facts.album_covers.len() <= 2500 =>
        {
            Outcome::Found(Box::new(Payload { facts, movie: None }))
        }
        // An item without a name or a page in the languages that we read.
        None if key.provider == "wikidata"
            && crate::catalog::optional::wikidata_item(key, &data).is_some() =>
        {
            Outcome::Missing
        }
        _ if !data["error"].is_null() => Outcome::invalid("provider answered with an error"),
        _ => Outcome::invalid("record did not parse, or names another ID"),
    }
}
