//! Text lookup of a recording with an artist and a duration. MusicBrainz
//! results must agree, then stores are asked for songs it lacks. Every step is
//! a normal source record, so the next one follows from the key and saved
//! choices. A wrong match is worse than none.
use super::{
    candidates::{Choice, Query},
    discography::{title_key, variant},
    screen::text,
};
use crate::movies::SourceKey;
use anyhow::Result;
use heya_metadata_api::StoreRecording;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use std::collections::BTreeSet;

const KIND: &str = "search_recording";
/// Stores list editions. MusicBrainz groups them.
const GROUP_KIND: &str = "search_release_group";
const ALBUM_KIND: &str = "search_release";
/// Every search that can continue at another provider.
pub(crate) const KINDS: [&str; 3] = [KIND, GROUP_KIND, ALBUM_KIND];
const STORES: [&str; 2] = ["deezer", "apple"];
const DURATION_MS: u64 = 3000;
/// The part of a song's length by which the only agreeing entry may differ,
/// when none is closer. Rips add silence, and sources measure differently.
const LEEWAY: u64 = 10;
// Store clocks round to seconds. Entries this close have the same length.
const SAME_MS: u64 = 1000;
const LIMIT: &str = "25";
// Many recordings share a popular title and artist. Read them all to judge.
const MUSICBRAINZ_LIMIT: &str = "100";
/// Stores receive the artist and title only, under a generic client name.
const CLIENT: &str = "MetadataClient/1.0";

/// What the caller asked for. It travels in each search key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wanted {
    pub title: String,
    pub artist: Option<String>,
    pub duration_ms: Option<i64>,
    /// Tracks we have of an album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracks: Option<i32>,
    /// Other readings of an album title that ends in the source tag of a rip.
    /// A record must still agree in every other way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readings: Vec<String>,
    /// Set on the one MusicBrainz check of a store's recording code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Store identity and ID to use if MusicBrainz does not know the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<(String, String)>,
}

impl Wanted {
    pub fn new(title: &str, artist: Option<&str>, duration_ms: Option<i64>) -> Self {
        Self {
            title: title.trim().to_lowercase(),
            artist: artist.map(|a| a.trim().to_lowercase()),
            duration_ms,
            ..Default::default()
        }
    }

    // Without both, a title can name many songs. Never bind one automatically.
    fn complete(&self) -> bool {
        self.artist.is_some() && self.duration_ms.is_some()
    }
}

/// The text before the source tag that ends a rip's title: "X WEB", "X [CDM]"
/// or "X-Promo CDS". Brackets mark a tag in any spelling. Without them only
/// capitals do.
fn cut_tag(title: &str) -> Option<&str> {
    let title = title.trim();
    if let Some(inner) = title.strip_suffix([')', ']'])
        && let Some((head, tag)) = inner.rsplit_once(['(', '['])
    {
        return source_tag(&tag.trim().to_ascii_uppercase()).then(|| head.trim_end());
    }
    let (head, tag) = title.rsplit_once([' ', '-'])?;
    source_tag(tag).then(|| head.trim_end_matches([' ', '-']))
}

fn source_tag(tag: &str) -> bool {
    matches!(
        tag,
        "WEB" | "CDS" | "CDM" | "CDR" | "VLS" | "VINYL" | "PROMO CDS" | "PROMO CDM"
    )
}

/// "X EP WEB" also reads "X EP" and "X". A name can truly end in such a word,
/// so the untouched title comes first.
pub(crate) fn untagged(title: &str) -> Vec<String> {
    let Some(head) = cut_tag(title).filter(|head| !head.is_empty()) else {
        return Vec::new();
    };
    let head = head.to_lowercase();
    let short = [" ep", " promo", "-promo"]
        .iter()
        .find_map(|word| head.strip_suffix(word))
        .map(|short| short.trim_end_matches([' ', '-']).to_owned());
    std::iter::once(head).chain(short).collect()
}

fn wanted(key: &SourceKey) -> Option<(Query, Wanted)> {
    if key.kind != KIND || !matches!(key.provider.as_str(), "musicbrainz" | "deezer" | "apple") {
        return None;
    }
    let mut query: Query = serde_json::from_str(&key.external).ok()?;
    let wanted = query.store.take()?;
    Some((query, wanted))
}

/// An album search that carries our artist, at MusicBrainz or a store.
fn album(key: &SourceKey) -> Option<(Query, Wanted)> {
    match (key.provider.as_str(), key.kind.as_str()) {
        ("musicbrainz", GROUP_KIND) | ("deezer" | "apple", ALBUM_KIND) => {}
        _ => return None,
    }
    let mut query: Query = serde_json::from_str(&key.external).ok()?;
    let wanted = query.store.take()?;
    Some((query, wanted))
}

pub(crate) fn requested(key: &SourceKey) -> Option<Wanted> {
    wanted(key).map(|(_, wanted)| wanted)
}

/// True if MusicBrainz results for this search must agree with the request:
/// a lookup with an artist and a duration, or the check of a recording code.
/// Other searches keep every result for a person to browse.
pub(crate) fn judged(key: &SourceKey) -> bool {
    key.provider == "musicbrainz"
        && wanted(key).is_some_and(|(_, w)| w.isrc.is_some() || w.complete())
}

/// Deezer text search is on unless the operator turns it off. Lookups by Deezer
/// ID do not depend on this.
fn deezer_search() -> bool {
    std::env::var("HEYA_METADATA_DEEZER_SEARCH").as_deref() != Ok("false")
}

/// True for a recording text search with an artist and a duration, which scans
/// send. It waits behind lookups by ID, and its empty answer stays for 30 days.
pub(crate) fn strict(key: &SourceKey) -> bool {
    wanted(key).is_some_and(|(_, w)| w.isrc.is_none() && w.complete())
        || (key.kind == ALBUM_KIND && album(key).is_some())
}

// Lucene reads these as operators, also in parts of a quoted phrase.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if "+-&|!(){}[]^\"~*?:\\/".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The MusicBrainz query and result limit. A complete request names both the
/// recording and the artist. Other searches send their text unchanged.
pub(crate) fn musicbrainz_query(key: &SourceKey, query: &Query) -> (String, &'static str) {
    if let Some((_, wanted)) = wanted(key)
        && wanted.isrc.is_none()
        && wanted.complete()
        && let Some(artist) = &wanted.artist
    {
        return (
            format!(
                "recording:\"{}\" AND artist:\"{}\"",
                escape(&split_featured(&wanted.title).0),
                escape(&split_featured(artist).0)
            ),
            MUSICBRAINZ_LIMIT,
        );
    }
    let title = escape(&query.query);
    let field = match key.kind.as_str() {
        "search_release_group" => "releasegroup",
        "search_release" => "release",
        "search_artist" => return (format!("artist:\"{title}\" OR alias:\"{title}\""), "20"),
        // A code search is already a finished query.
        _ if query.store.as_ref().is_some_and(|s| s.isrc.is_some()) => {
            return (query.query.clone(), "20");
        }
        _ => return (title, "20"),
    };
    let mut search = format!("{field}:\"{title}\"");
    if let Some(wanted) = &query.store
        && key.kind == GROUP_KIND
        && !wanted.readings.is_empty()
    {
        for other in &wanted.readings {
            search += &format!(" OR {field}:\"{}\"", escape(other));
        }
        search = format!("({search})");
    }
    if let Some(artist) = &query.artist {
        search += &format!(" AND artist:\"{}\"", escape(&split_featured(artist).0));
    }
    (search, "20")
}

// "(feat. X)" and "feat. X" name a credit and are not part of the title.
pub(crate) fn split_featured(value: &str) -> (String, String) {
    let lower = value.to_ascii_lowercase();
    let found = [
        "(feat.",
        "(feat ",
        "(ft.",
        "(ft ",
        "(featuring ",
        "[feat.",
        "[feat ",
        "[ft.",
        "[ft ",
        "[featuring ",
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
    ]
    .iter()
    .filter_map(|marker| lower.find(marker).map(|at| (at, marker.len())))
    .min();
    let Some((at, len)) = found else {
        return (value.trim().to_owned(), String::new());
    };
    let rest = &value[at + len..];
    let bracketed = value[at..].starts_with(['(', '[']);
    let end = if bracketed {
        rest.find([')', ']'])
    } else {
        [" (", " [", " - "]
            .iter()
            .filter_map(|m| rest.find(m))
            .min()
    };
    let (names, tail) = match end {
        Some(end) => (&rest[..end], &rest[end + usize::from(bracketed)..]),
        None => (rest, ""),
    };
    (
        format!("{} {}", value[..at].trim(), tail.trim())
            .trim()
            .to_owned(),
        names.trim().to_owned(),
    )
}

/// Every name in a credit, as search keys.
pub(crate) fn artist_keys(credit: &str) -> Vec<String> {
    let (head, featured) = split_featured(credit);
    names(&head)
        .into_iter()
        .chain(names(&featured))
        .map(|name| super::lookup::name_key(&name))
        .filter(|name| !name.is_empty())
        .collect()
}

fn names(credit: &str) -> Vec<String> {
    let mut credit = credit.to_lowercase();
    for separator in [
        ",", ";", " & ", " and ", " x ", " × ", " vs. ", " vs ", " + ", " with ", "/",
    ] {
        credit = credit.replace(separator, "\n");
    }
    credit
        .lines()
        .map(|name| title_key(name.trim()))
        .filter(|name| !name.is_empty())
        .collect()
}

struct Credits {
    // The credit without featured names, so "AC/DC" can equal "AC DC".
    head: String,
    joint: Vec<String>,
    featured: BTreeSet<String>,
}

impl Credits {
    fn new(artist: &str, title_featured: &str) -> Self {
        let (head, featured) = split_featured(artist);
        Self {
            head: title_key(&head),
            joint: names(&head),
            featured: names(&featured)
                .into_iter()
                .chain(names(title_featured))
                .collect(),
        }
    }

    fn all(&self) -> BTreeSet<&String> {
        self.joint.iter().chain(&self.featured).collect()
    }

    // Any order is the same credit. A name may be missing only when the side
    // that has it marks it as featured, and the main artists match.
    fn agrees(&self, other: &Self) -> bool {
        if self.head.is_empty() || other.head.is_empty() {
            return false;
        }
        if self.head == other.head {
            return self.featured.is_subset(&other.featured)
                || other.featured.is_subset(&self.featured);
        }
        let (ours, theirs) = (self.all(), other.all());
        if ours == theirs {
            return true;
        }
        let omits = |fewer: &BTreeSet<&String>, more: &BTreeSet<&String>, side: &Self| {
            fewer.is_subset(more) && more.difference(fewer).all(|n| side.featured.contains(*n))
        };
        !self.joint.is_empty()
            && self.joint.first() == other.joint.first()
            && (omits(&ours, &theirs, other) || omits(&theirs, &ours, self))
    }
}

// Words that make a different recording of a song.
fn versions(title: &str) -> BTreeSet<&'static str> {
    let lower = title.to_lowercase();
    let mut found: BTreeSet<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|word| match word {
            "mix" | "remix" | "remixed" | "rmx" => Some("mix"),
            "live" => Some("live"),
            "instrumental" | "inst" => Some("instrumental"),
            "acoustic" => Some("acoustic"),
            "edit" | "edited" => Some("edit"),
            "extended" => Some("extended"),
            "slowed" => Some("slowed"),
            "nightcore" => Some("nightcore"),
            "karaoke" => Some("karaoke"),
            "cover" => Some("cover"),
            "spedup" => Some("sped up"),
            _ => None,
        })
        .collect();
    if ["sped up", "sped-up", "speed up"]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        found.insert("sped up");
    }
    // The discography helper also reads markers in other scripts.
    found.extend(variant(title));
    found
}

struct Entry {
    id: String,
    title: String,
    // Live, instrumental and similar albums mark tracks that have plain titles.
    album: String,
    disambiguation: String,
    artist: String,
    duration_ms: Option<i64>,
    isrc: Option<String>,
    date: Option<String>,
}

struct Reading {
    title: String,
    versions: BTreeSet<&'static str>,
    credits: Credits,
}

fn reading(title: &str, note: &str, artist: &str) -> Reading {
    let (clean, featured) = split_featured(title);
    Reading {
        title: title_key(&clean),
        versions: versions(&format!("{clean} {note}")),
        credits: Credits::new(artist, &featured),
    }
}

fn agrees(wanted: &Wanted, entry: &Entry, near: bool) -> bool {
    let artist = wanted.artist.as_deref();
    let ours = reading(&wanted.title, "", artist.unwrap_or_default());
    let theirs = reading(&entry.title, &entry.disambiguation, &entry.artist);
    !ours.title.is_empty()
        && ours.title == theirs.title
        && ours.versions == theirs.versions
        && variant(&entry.album).is_none_or(|album| {
            !matches!(album, "live" | "instrumental" | "acoustic") || ours.versions.contains(album)
        })
        && (artist.is_none() || ours.credits.agrees(&theirs.credits))
        && wanted.duration_ms.is_none_or(|ours| {
            entry.duration_ms.is_some_and(|theirs| {
                let slack = if near {
                    DURATION_MS
                } else {
                    ours.unsigned_abs() / LEEWAY
                };
                theirs > 0 && ours.abs_diff(theirs) <= slack
            })
        })
}

fn same_song(a: &Entry, b: &Entry) -> bool {
    if let (Some(a), Some(b)) = (&a.isrc, &b.isrc)
        && a.eq_ignore_ascii_case(b)
    {
        return true;
    }
    let (x, y) = (
        reading(&a.title, &a.disambiguation, &a.artist),
        reading(&b.title, &b.disambiguation, &b.artist),
    );
    x.title == y.title
        && x.versions == y.versions
        && x.credits.all() == y.credits.all()
        && a.duration_ms
            .zip(b.duration_ms)
            .is_some_and(|(a, b)| a.abs_diff(b) <= SAME_MS)
}

fn isrc_code(value: &str) -> Option<String> {
    let code = value.replace(['-', ' '], "").to_ascii_uppercase();
    (code.len() == 12 && code.bytes().all(|c| c.is_ascii_alphanumeric())).then_some(code)
}

fn entries(provider: &str, data: &Value) -> Option<Vec<Entry>> {
    let apple = provider == "apple";
    let rows = data[if apple { "results" } else { "data" }].as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| {
                if apple && (row["wrapperType"] != "track" || row["kind"] != "song") {
                    return None;
                }
                let id = row[if apple { "trackId" } else { "id" }]
                    .as_u64()
                    .filter(|n| *n > 0)?;
                let mut title = text(&row[if apple { "trackName" } else { "title" }])?;
                if let Some(version) = text(&row["title_version"])
                    && !title.contains(&version)
                {
                    title = format!("{title} {version}");
                }
                Some(Entry {
                    id: id.to_string(),
                    title,
                    album: if apple {
                        text(&row["collectionName"])
                    } else {
                        text(&row["album"]["title"])
                    }
                    .unwrap_or_default(),
                    disambiguation: String::new(),
                    artist: if apple {
                        text(&row["artistName"])
                    } else {
                        text(&row["artist"]["name"])
                    }?,
                    duration_ms: if apple {
                        row["trackTimeMillis"].as_i64()
                    } else {
                        row["duration"].as_i64().and_then(|n| n.checked_mul(1000))
                    }
                    .filter(|n| *n > 0),
                    isrc: text(&row["isrc"]).and_then(|v| isrc_code(&v)),
                    date: text(&row["releaseDate"])
                        .and_then(|v| v.split('T').next().map(str::to_owned)),
                })
            })
            .collect(),
    )
}

fn choice(entry: Entry, provider: &str, bind: bool) -> Choice {
    Choice {
        kind: "recording".into(),
        ids: [(provider.into(), entry.id.clone())].into(),
        title: format!("{} — {}", entry.artist, entry.title),
        date: entry.date,
        recording: None,
        artist: Some(entry.artist.clone()),
        duration_ms: entry.duration_ms,
        store: Some(StoreRecording {
            provider: provider.into(),
            id: entry.id,
            title: entry.title,
            artists: vec![entry.artist],
            duration_ms: entry.duration_ms,
            isrc: entry.isrc,
        }),
        bind,
    }
}

struct Album {
    id: String,
    title: String,
    artist: String,
    tracks: i64,
    date: Option<String>,
}

fn albums(provider: &str, data: &Value) -> Option<Vec<Album>> {
    let apple = provider == "apple";
    let rows = data[if apple { "results" } else { "data" }].as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| {
                let id = row[if apple { "collectionId" } else { "id" }]
                    .as_u64()
                    .filter(|n| *n > 0)?;
                let mut title = text(&row[if apple { "collectionName" } else { "title" }])?;
                for suffix in [" - Single", " - EP"] {
                    if apple && let Some(plain) = title.strip_suffix(suffix) {
                        title = plain.to_owned();
                    }
                }
                Some(Album {
                    id: id.to_string(),
                    title,
                    artist: if apple {
                        text(&row["artistName"])
                    } else {
                        text(&row["artist"]["name"])
                    }?,
                    tracks: row[if apple { "trackCount" } else { "nb_tracks" }].as_i64()?,
                    date: text(&row["releaseDate"])
                        .and_then(|v| v.split('T').next().map(str::to_owned)),
                })
            })
            .collect(),
    )
}

fn same_album(wanted: &Wanted, title: &str, album: &Album) -> bool {
    let ours = reading(title, "", wanted.artist.as_deref().unwrap_or_default());
    let theirs = reading(&album.title, "", &album.artist);
    // A store shows one main artist where a joint album has several.
    let credited = ours.credits.agrees(&theirs.credits)
        || ours.credits.joint.contains(&theirs.credits.head)
        || theirs.credits.joint.contains(&ours.credits.head);
    !ours.title.is_empty()
        && ours.title == theirs.title
        && ours.versions == theirs.versions
        && credited
}

/// Albums with our title and artist. One binds when its track count fits: the
/// same number, or more when we have several of its tracks. A single and an
/// album can share a title, so one loose track never names an album.
fn parse_albums(key: &SourceKey, wanted: &Wanted, data: &Value) -> Option<Vec<Choice>> {
    let mut found: Vec<Album> = Vec::new();
    for title in std::iter::once(&wanted.title).chain(&wanted.readings) {
        for album in albums(&key.provider, data)? {
            // Stores repeat an album for other regions and clean versions.
            if same_album(wanted, title, &album)
                && found.iter().all(|other| other.tracks != album.tracks)
            {
                found.push(album);
            }
        }
        if !found.is_empty() {
            break;
        }
    }
    let ours = wanted.tracks.map(i64::from);
    let fits = |album: &&Album| ours == Some(album.tracks);
    let larger = |album: &&Album| ours.is_some_and(|n| n > 1 && album.tracks > n);
    let bound = found.iter().find(fits).or_else(|| {
        let mut larger = found.iter().filter(larger);
        larger.next().filter(|_| larger.next().is_none())
    });
    let bound = bound.map(|album| album.id.clone());
    if let Some(id) = &bound {
        found.retain(|album| album.id == *id);
    }
    Some(
        found
            .into_iter()
            .map(|album| Choice {
                kind: "release".into(),
                ids: [(key.provider.clone(), album.id)].into(),
                title: album.title,
                date: album.date,
                recording: None,
                artist: Some(album.artist),
                duration_ms: None,
                store: None,
                bind: bound.is_some(),
            })
            .collect(),
    )
}

/// The agreeing entries, with those of one song together.
fn agreeing_songs(wanted: &Wanted, entries: Vec<Entry>, near: bool) -> Vec<Vec<Entry>> {
    let mut songs: Vec<Vec<Entry>> = Vec::new();
    for entry in entries {
        if !agrees(wanted, &entry, near) {
            continue;
        }
        let (matching, mut others): (Vec<_>, Vec<_>) = songs
            .into_iter()
            .partition(|song| song.iter().any(|other| same_song(other, &entry)));
        let mut song: Vec<_> = matching.into_iter().flatten().collect();
        song.push(entry);
        others.push(song);
        songs = others;
    }
    songs
}

/// Keep one entry of each agreeing song. Only a single song can bind.
pub(crate) fn parse(key: &SourceKey, data: &Value) -> Option<Vec<Choice>> {
    if let Some((_, wanted)) = album(key) {
        if !data["error"].is_null() || !data["errorMessage"].is_null() {
            return None;
        }
        return parse_albums(key, &wanted, data);
    }
    let (_, wanted) = wanted(key)?;
    if !data["error"].is_null() || !data["errorMessage"].is_null() {
        return None;
    }
    let mut songs = agreeing_songs(&wanted, entries(&key.provider, data)?, true);
    if songs.is_empty() && wanted.complete() {
        songs = agreeing_songs(&wanted, entries(&key.provider, data)?, false);
        // Several versions with other lengths say nothing about ours.
        if songs.len() > 1 {
            songs.clear();
        }
    }
    let bind = wanted.complete() && songs.len() == 1;
    Some(
        songs
            .into_iter()
            .take(20)
            .filter_map(|mut song| {
                // Prefer an entry whose recording code MusicBrainz can check.
                let best = song.iter().position(|e| e.isrc.is_some()).unwrap_or(0);
                (!song.is_empty()).then(|| choice(song.swap_remove(best), &key.provider, bind))
            })
            .collect(),
    )
}

/// Apply the same agreement to MusicBrainz recordings. Only agreeing ones stay.
/// A single one binds. A request carries no album, so several recordings of one
/// song cannot be told apart and need a selection, like different songs.
pub(crate) fn parse_musicbrainz(key: &SourceKey, data: &Value) -> Option<Vec<Choice>> {
    let (_, wanted) = wanted(key)?;
    let rows = data["recordings"].as_array()?;
    // A cut list can hide another recording of the same request.
    let complete = data["count"]
        .as_u64()
        .is_none_or(|count| count <= rows.len() as u64);
    let agreeing = |near| -> Vec<&Value> {
        rows.iter()
            .filter(|row| row["video"] != true && agrees(&wanted, &musicbrainz_entry(row), near))
            .collect()
    };
    let mut agreeing_rows = agreeing(true);
    // One recording with another length is still our song. Of several, a store
    // may know the right one, so those do not end the search.
    if agreeing_rows.is_empty() && wanted.complete() {
        agreeing_rows = agreeing(false);
        if agreeing_rows.len() != 1 || !complete {
            agreeing_rows.clear();
        }
    }
    let agreeing = agreeing_rows;
    // A store's code already names the song, so a person can still judge it.
    if agreeing.is_empty() && wanted.isrc.is_some() {
        return super::candidates::music("recording", data);
    }
    let bind = agreeing.len() == 1 && complete && wanted.complete();
    let mut choices =
        super::candidates::music("recording", &serde_json::json!({"recordings": agreeing}))?;
    if let [only] = choices.as_mut_slice() {
        only.bind = bind;
    }
    Some(choices)
}

fn musicbrainz_entry(row: &Value) -> Entry {
    Entry {
        id: String::new(),
        title: text(&row["title"]).unwrap_or_default(),
        album: String::new(),
        disambiguation: text(&row["disambiguation"]).unwrap_or_default(),
        artist: super::candidates::credit(row).unwrap_or_default(),
        duration_ms: row["length"].as_i64(),
        isrc: None,
        date: None,
    }
}

/// One search request with the artist and title, and nothing else.
pub(crate) fn request(
    client: &reqwest::Client,
    origin: &str,
    key: &SourceKey,
) -> Option<reqwest::RequestBuilder> {
    let albums = key.kind == ALBUM_KIND;
    let (_, wanted) = if albums { album(key)? } else { wanted(key)? };
    // The shortest reading finds the most. Results are compared with each one.
    let asked = wanted.readings.last().unwrap_or(&wanted.title);
    let title = split_featured(asked).0.replace('"', " ");
    let artist = wanted
        .artist
        .as_deref()
        .map(|a| split_featured(a).0.replace('"', " "));
    let request = match key.provider.as_str() {
        "deezer" => {
            // Deezer answers its quoted field filters with nothing.
            let query = match artist {
                Some(artist) => format!("{artist} {title}"),
                None => title,
            };
            let path = if albums { "album" } else { "track" };
            client
                .get(format!("{origin}/search/{path}"))
                .query(&[("q", query.as_str()), ("limit", LIMIT)])
        }
        "apple" => {
            let term = match artist {
                Some(artist) => format!("{artist} {title}"),
                None => title,
            };
            client.get(format!("{origin}/search")).query(&[
                ("term", term.as_str()),
                ("media", "music"),
                ("entity", if albums { "album" } else { "song" }),
                ("country", "US"),
                ("limit", LIMIT),
            ])
        }
        _ => return None,
    };
    Some(request.header(reqwest::header::USER_AGENT, CLIENT))
}

fn search_key(
    provider: &str,
    kind: &str,
    query: String,
    year: Option<i32>,
    wanted: Wanted,
) -> Result<SourceKey> {
    let query = Query {
        query,
        year,
        imdb: false,
        artist: None,
        store: Some(wanted),
    };
    Ok(SourceKey::new(
        provider,
        kind,
        &serde_json::to_string(&query)?,
        "und",
    ))
}

fn detail(provider: &str, kind: &str, id: &str) -> SourceKey {
    SourceKey::new(provider, kind, id, "und")
}

// A store without a configured worker adapter cannot answer.
async fn enabled<'a>(db: impl sqlx::PgExecutor<'a>, provider: &str) -> Result<bool> {
    if provider == "deezer" && !deezer_search() {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar("SELECT automatic FROM provider_gate WHERE provider=$1")
            .bind(provider)
            .fetch_optional(db)
            .await?
            .unwrap_or(false),
    )
}

/// The request that follows a finished search, or None if its choices are the
/// answer. A failed or paused search never reaches this function.
pub(crate) async fn follow(
    db: &mut sqlx::PgConnection,
    key: &SourceKey,
    choices: &[Choice],
) -> Result<Option<SourceKey>> {
    let Some((query, mut wanted)) = wanted(key).or_else(|| album(key)) else {
        return Ok(None);
    };
    let (search, kind) = if key.kind == KIND {
        (KIND, "recording")
    } else {
        (ALBUM_KIND, "release")
    };
    let bound = match choices {
        [only] if only.bind => Some(only),
        _ => None,
    };
    let stores = match key.provider.as_str() {
        "musicbrainz" if bound.is_some() => {
            return Ok(bound
                .and_then(|only| only.ids.get("musicbrainz"))
                .map(|id| detail("musicbrainz", kind, id)));
        }
        "musicbrainz" if choices.is_empty() && wanted.isrc.is_some() => {
            return Ok(wanted
                .picked
                .map(|(provider, id)| detail(&provider, kind, &id)));
        }
        "musicbrainz" if choices.is_empty() => &STORES[..],
        provider @ ("deezer" | "apple") => {
            if key.kind == ALBUM_KIND
                && let Some(id) = bound.and_then(|c| c.ids.get(provider))
            {
                return Ok(Some(detail(provider, kind, id)));
            }
            if let Some(store) = bound.and_then(|c| c.store.as_ref()) {
                let Some(code) = store.isrc.clone() else {
                    return Ok(Some(detail(provider, kind, &store.id)));
                };
                wanted.isrc = Some(code.clone());
                wanted.picked = Some((provider.into(), store.id.clone()));
                let text = format!("isrc:{code}");
                return Ok(Some(search_key(
                    "musicbrainz",
                    KIND,
                    text,
                    query.year,
                    wanted,
                )?));
            }
            if provider == "apple" || !choices.is_empty() {
                return Ok(None);
            }
            &STORES[1..]
        }
        _ => return Ok(None),
    };
    for &store in stores {
        if enabled(&mut *db, store).await? {
            return Ok(Some(search_key(
                store,
                search,
                query.query,
                query.year,
                wanted,
            )?));
        }
    }
    Ok(None)
}

/// Follow a search that an immediate discovery found already settled.
pub(crate) async fn after(pool: &PgPool, key: &SourceKey) -> Result<Option<SourceKey>> {
    let choices: Option<Json<Vec<Choice>>> = sqlx::query_scalar(
        "SELECT document FROM source_record WHERE (provider,kind,external,language)=($1,$2,$3,$4)
         AND state='ready' AND fresh_until>now()",
    )
    .bind(&key.provider)
    .bind(&key.kind)
    .bind(&key.external)
    .bind(&key.language)
    .fetch_optional(pool)
    .await?;
    let Some(Json(choices)) = choices else {
        return Ok(None);
    };
    follow(&mut *pool.acquire().await?, key, &choices).await
}

#[cfg(test)]
mod tests;
