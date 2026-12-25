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
use heya_metadata_api::{
    StoreClue, StoreRecording,
    versions::{
        Agreement, SAME_CUT_MS, STORE_CLOCK_MS, Word, agreement, same_names, spelled, words,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const KIND: &str = "search_recording";
/// Stores list editions. MusicBrainz groups them.
const GROUP_KIND: &str = "search_release_group";
const ALBUM_KIND: &str = "search_release";
const STORES: [&str; 2] = ["deezer", "apple"];
/// The part of a song's length by which the only agreeing entry may differ,
/// when none is closer. Rips add silence, and sources measure differently.
const LEEWAY: u64 = 10;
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
    /// Set on the one MusicBrainz check of a store's barcode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    /// The Deezer number from the files. It is asked instead of a first search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clue: Option<StoreClue>,
    /// The recording code from a song's files. It is looked up when no clue is
    /// given, and compared with the clue's record otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The lengths of an album's songs, where we have them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seconds: Vec<u32>,
    /// A store album that a search found, now read to compare its lengths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Set while the number's recording code chooses between several
    /// recordings that MusicBrainz cannot tell apart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub choose: bool,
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
    pub(crate) fn complete(&self) -> bool {
        self.artist.is_some() && self.duration_ms.is_some()
    }

    /// Set while the store is asked for the code from the files.
    fn by_code(&self) -> bool {
        self.clue.is_none() && self.code.is_some() && self.isrc.is_some()
    }

    /// Whether a number or a code from the files leads this request. Then the
    /// title and the length say if the record is ours, whoever is credited.
    fn numbered(&self) -> bool {
        self.duration_ms.is_some()
            && (self.clue.is_some() || self.by_code() || self.isrc.is_some() && self.choose)
    }

    /// Search on as if the files held no number.
    fn forget(&mut self) {
        self.clue = None;
        self.code = None;
        self.isrc = None;
    }
}

/// The text before the source tag that ends a rip's title: "X WEB", "X [CDM]"
/// or "X-Promo CDS". Brackets mark a tag in any spelling. Without them only
/// capitals do. Release groups name their files so, wherever they are kept.
/// The songs still have to prove the shorter title.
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
        // MusicBrainz is asked for a release only by barcode.
        ("musicbrainz", GROUP_KIND | ALBUM_KIND) | ("deezer" | "apple", ALBUM_KIND) => {}
        _ => return None,
    }
    let mut query: Query = serde_json::from_str(&key.external).ok()?;
    let wanted = query.store.take()?;
    Some((query, wanted))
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
fn versions(title: &str) -> BTreeSet<Word> {
    let mut found = words(title);
    // The discography helper reads markers in more scripts.
    found.extend(variant(title).into_iter().flat_map(words));
    found
}

#[derive(Clone)]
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
    versions: BTreeSet<Word>,
    /// The title with its note.
    noted: String,
    credits: Credits,
}

fn reading(title: &str, note: &str, artist: &str) -> Reading {
    let (clean, featured) = split_featured(title);
    let noted = format!("{clean} ({note})");
    Reading {
        title: title_key(&clean),
        versions: versions(&noted),
        noted,
        credits: Credits::new(artist, &featured),
    }
}

fn agrees(wanted: &Wanted, entry: &Entry, near: bool) -> bool {
    version_of(wanted, entry, near) == Some(Agreement::Same)
}

/// What the version words say of an entry that has our title, credit and
/// length. None for any other entry.
fn version_of(wanted: &Wanted, entry: &Entry, near: bool) -> Option<Agreement> {
    let artist = wanted.artist.as_deref();
    let ours = reading(&wanted.title, "", artist.unwrap_or_default());
    let theirs = reading(&entry.title, &entry.disambiguation, &entry.artist);
    let said = spelled(&ours.noted) == spelled(&theirs.noted);
    let fits = !ours.title.is_empty()
        && ours.title == theirs.title
        && variant(&entry.album).is_none_or(|album| {
            !matches!(album, "live" | "instrumental" | "acoustic")
                || words(album).is_subset(&ours.versions)
        })
        && (artist.is_none() || ours.credits.agrees(&theirs.credits))
        && wanted.duration_ms.is_none_or(|ours| {
            entry.duration_ms.is_some_and(|theirs| {
                let slack = if near {
                    SAME_CUT_MS
                } else {
                    // Far off, both have to say the same about the version.
                    if said {
                        (ours.unsigned_abs() / LEEWAY).max(SAME_CUT_MS)
                    } else {
                        SAME_CUT_MS
                    }
                };
                theirs > 0 && ours.abs_diff(theirs) <= slack
            })
        });
    fits.then(|| {
        if same_names(&ours.noted, &theirs.noted, "") {
            agreement(&ours.versions, &theirs.versions)
        } else {
            Agreement::Other
        }
    })
}

/// The entries that are our song, and whether only a person can tell. Without
/// one that agrees, a single entry at our length may leave out "radio" or
/// "edit", and one with a word that was not measured goes to review.
fn ours<T>(
    wanted: &Wanted,
    rows: Vec<T>,
    near: bool,
    entry: impl Fn(&T) -> Entry,
) -> (Vec<T>, bool) {
    let mut found: Vec<(Agreement, T)> = rows
        .into_iter()
        .filter_map(|row| Some((version_of(wanted, &entry(&row), near)?, row)))
        .collect();
    let has = |found: &[(Agreement, T)], wanted| found.iter().any(|(said, _)| *said == wanted);
    let (kept, review) = if has(&found, Agreement::Same) {
        (Agreement::Same, false)
    } else if near && found.len() == 1 && has(&found, Agreement::IfAlone) {
        (Agreement::IfAlone, false)
    } else {
        (Agreement::Unsure, true)
    };
    found.retain(|(said, _)| *said == kept);
    // Nothing to look at is no question for a person.
    let review = review && !found.is_empty();
    (found.into_iter().map(|(_, row)| row).collect(), review)
}

/// Whether the record behind a number or a code from the files is our song.
/// The credit is not compared, and notes that make no version do not count.
fn leads_to(wanted: &Wanted, entry: &Entry) -> bool {
    let wanted = Wanted {
        title: without_notes(&wanted.title),
        artist: None,
        ..wanted.clone()
    };
    let entry = Entry {
        title: without_notes(&entry.title),
        ..entry.clone()
    };
    wanted.duration_ms.is_some() && agrees(&wanted, &entry, true)
}

/// A title without "(Original Mix)" and "(prod. X)".
fn without_notes(title: &str) -> String {
    let mut text = title.to_lowercase();
    let mut from = 0;
    while let Some(open) = text[from..].find(['(', '[']).map(|at| at + from) {
        let Some(close) = text[open..].find([')', ']']).map(|at| at + open) else {
            break;
        };
        let note = text[open + 1..close].trim();
        let producer = ["prod.", "prod ", "produced by "]
            .iter()
            .any(|word| note.starts_with(word));
        if producer || note == "original mix" {
            text.replace_range(open..=close, " ");
        }
        from = open + 1;
    }
    let text = text.trim();
    text.strip_suffix(" - original mix")
        .unwrap_or(text)
        .trim()
        .to_owned()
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
        && agreement(&x.versions, &y.versions) == Agreement::Same
        && same_names(&x.noted, &y.noted, "")
        && x.credits.all() == y.credits.all()
        && a.duration_ms
            .zip(b.duration_ms)
            .is_some_and(|(a, b)| a.abs_diff(b) <= STORE_CLOCK_MS)
}

pub(crate) fn isrc_code(value: &str) -> Option<String> {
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
        barcode: None,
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

/// Whether a release by this title and credit is the album that is wanted.
pub(crate) fn release_names(wanted: &Wanted, title: &str, artist: &str) -> bool {
    let album = Album {
        title: title.to_lowercase(),
        artist: artist.to_lowercase(),
        id: String::new(),
        tracks: 0,
        date: None,
    };
    std::iter::once(&wanted.title)
        .chain(&wanted.readings)
        .any(|ours| same_album(wanted, ours, &album))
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
        && agreement(&ours.versions, &theirs.versions) == Agreement::Same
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
                barcode: None,
                bind: bound.is_some(),
            })
            .collect(),
    )
}

/// An album's songs as an answer lists them, checked against ours.
pub(crate) struct Listing<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    /// The length of every song, 0 where unknown.
    pub seconds: Vec<u32>,
}

/// Whether an album that a number or a barcode led to is ours: title, artist,
/// number of songs and song lengths, all of them. An unknown length proves
/// nothing.
pub(crate) fn fits(wanted: &Wanted, listing: &Listing) -> bool {
    if wanted.clue.is_none() {
        return false;
    }
    let album = Album {
        id: String::new(),
        title: listing.title.to_owned(),
        artist: listing.artist.to_owned(),
        tracks: 0,
        date: None,
    };
    let named = |wanted: &Wanted, album: &Album| {
        std::iter::once(&wanted.title)
            .chain(&wanted.readings)
            .any(|title| same_album(wanted, title, album))
    };
    let theirs = listing.seconds.len();
    // As many songs, or more when we have several of them.
    let counted = wanted
        .tracks
        .and_then(|n| usize::try_from(n).ok())
        .is_some_and(|ours| ours == theirs || ours > 1 && theirs > ours);
    let slack = u32::try_from(SAME_CUT_MS / 1000).unwrap_or(0);
    if !counted || !lengths_agree(&wanted.seconds, &listing.seconds, |_| slack) {
        return false;
    }
    // With every length agreeing, an artist written with other accents, or
    // with "æ" for "ae", is the same one.
    named(wanted, &album)
        || named(
            &Wanted {
                artist: wanted.artist.as_deref().map(unaccented),
                ..wanted.clone()
            },
            &Album {
                artist: unaccented(&album.artist),
                title: album.title.clone(),
                ..album
            },
        )
}

fn unaccented(name: &str) -> String {
    name.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .fold(String::new(), |mut plain, c| {
            match c {
                'æ' => plain.push_str("ae"),
                c => plain.push(c),
            }
            plain
        })
}

/// Every one of our lengths has a song of its own on the other side, no
/// further off than `slack` allows.
fn lengths_agree(ours: &[u32], theirs: &[u32], slack: impl Fn(u32) -> u32) -> bool {
    if ours.is_empty() {
        return false;
    }
    let (mut ours, mut theirs) = (ours.to_vec(), theirs.to_vec());
    ours.sort_unstable();
    theirs.sort_unstable();
    let mut others = theirs.into_iter().filter(|&n| n > 0);
    // Both are sorted, so the first one that is near enough is the best.
    ours.into_iter().all(|length| {
        let slack = slack(length);
        others
            .by_ref()
            .find(|&other| other + slack >= length)
            .is_some_and(|other| other <= length + slack)
    })
}

/// The store's record of an album that its search found. It binds when our
/// songs are no more than a tenth off, and is offered for review otherwise.
fn parse_check(provider: &str, ours: &[u32], data: &Value) -> Vec<Choice> {
    let apple = provider == "apple";
    let (record, tracks) = if apple {
        let Some(rows) = data["results"].as_array() else {
            return Vec::new();
        };
        let Some(record) = rows.iter().find(|r| r["wrapperType"] == "collection") else {
            return Vec::new();
        };
        let tracks: Vec<&Value> = rows.iter().filter(|r| r["kind"] == "song").collect();
        (record, tracks)
    } else {
        let tracks = data["tracks"]["data"].as_array();
        (data, tracks.into_iter().flatten().collect())
    };
    let Some((id, title, artist, count)) = record[if apple { "collectionId" } else { "id" }]
        .as_u64()
        .and_then(|id| {
            Some((
                id,
                text(&record[if apple { "collectionName" } else { "title" }])?,
                text(if apple {
                    &record["artistName"]
                } else {
                    &record["artist"]["name"]
                })?,
                record[if apple { "trackCount" } else { "nb_tracks" }].as_u64()?,
            ))
        })
    else {
        return Vec::new();
    };
    let theirs: Vec<u32> = tracks
        .iter()
        .map(|track| {
            let seconds = if apple {
                track["trackTimeMillis"]
                    .as_u64()
                    .map(|ms| (ms + 500) / 1000)
            } else {
                track["duration"].as_u64()
            };
            seconds.and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
        })
        .collect();
    let part = u32::try_from(LEEWAY).unwrap_or(10);
    let bind = theirs.len() as u64 == count && lengths_agree(ours, &theirs, |n| n / part);
    vec![Choice {
        kind: "release".into(),
        ids: [(provider.to_owned(), id.to_string())].into(),
        title,
        date: text(&record[if apple { "releaseDate" } else { "release_date" }])
            .and_then(|v| v.split('T').next().map(str::to_owned)),
        recording: None,
        artist: Some(artist),
        duration_ms: None,
        store: None,
        barcode: None,
        bind,
    }]
}

/// Deezer's answer for the number that the files gave. Nothing is offered for
/// review: it fits, or the search goes on.
fn parse_clue(wanted: &Wanted, albums: bool, data: &Value) -> Vec<Choice> {
    if !data["error"].is_null() {
        return Vec::new();
    }
    if !albums {
        let rows = serde_json::json!({ "data": [data] });
        let Some(found) = entries("deezer", &rows) else {
            return Vec::new();
        };
        if !wanted.numbered() {
            return Vec::new();
        }
        // The number and the code in the files name two recordings. Then the
        // record counts only like one that a search found.
        let contested = wanted.clue.is_some()
            && found.iter().any(|entry| {
                wanted.code.is_some() && entry.isrc.is_some() && wanted.code != entry.isrc
            });
        if contested && !wanted.complete() {
            return Vec::new();
        }
        return found
            .into_iter()
            .find(|entry| {
                if contested {
                    agrees(wanted, entry, true)
                } else {
                    leads_to(wanted, entry)
                }
            })
            .into_iter()
            .map(|entry| choice(entry, "deezer", true))
            .collect();
    }
    let Some((id, title, artist, count)) = data["id"].as_u64().and_then(|id| {
        Some((
            id,
            text(&data["title"])?,
            text(&data["artist"]["name"])?,
            usize::try_from(data["nb_tracks"].as_u64()?).ok()?,
        ))
    }) else {
        return Vec::new();
    };
    let seconds: Vec<u32> = data["tracks"]["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|track| {
            track["duration"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0)
        })
        .collect();
    let listing = Listing {
        title: &title,
        artist: &artist,
        seconds,
    };
    // A list that the answer cut short cannot be checked.
    if listing.seconds.len() != count || !fits(wanted, &listing) {
        return Vec::new();
    }
    vec![Choice {
        kind: "release".into(),
        ids: [("deezer".to_owned(), id.to_string())].into(),
        title,
        date: text(&data["release_date"]),
        recording: None,
        artist: Some(artist),
        duration_ms: None,
        store: None,
        barcode: text(&data["upc"])
            .filter(|code| code.len() >= 8 && code.bytes().all(|b| b.is_ascii_digit())),
        bind: true,
    }]
}

/// The agreeing entries, with those of one song together.
fn agreeing_songs(wanted: &Wanted, entries: Vec<Entry>, near: bool) -> (Vec<Vec<Entry>>, bool) {
    let mut songs: Vec<Vec<Entry>> = Vec::new();
    let (entries, review) = ours(wanted, entries, near, Entry::clone);
    for entry in entries {
        let (matching, mut others): (Vec<_>, Vec<_>) = songs
            .into_iter()
            .partition(|song| song.iter().any(|other| same_song(other, &entry)));
        let mut song: Vec<_> = matching.into_iter().flatten().collect();
        song.push(entry);
        others.push(song);
        songs = others;
    }
    (songs, review)
}

/// Keep one entry of each agreeing song. Only a single song can bind.
pub(crate) fn parse(key: &SourceKey, data: &Value) -> Option<Vec<Choice>> {
    if key.provider == "deezer"
        && let Some((_, wanted)) = album(key).or_else(|| wanted(key))
        && (wanted.clue.is_some() || wanted.by_code())
    {
        return Some(parse_clue(&wanted, key.kind == ALBUM_KIND, data));
    }
    if let Some((_, wanted)) = album(key) {
        if wanted.check.is_some() {
            return Some(parse_check(&key.provider, &wanted.seconds, data));
        }
        if !data["error"].is_null() || !data["errorMessage"].is_null() {
            return None;
        }
        return parse_albums(key, &wanted, data);
    }
    let (_, wanted) = wanted(key)?;
    if !data["error"].is_null() || !data["errorMessage"].is_null() {
        return None;
    }
    let (mut songs, mut review) = agreeing_songs(&wanted, entries(&key.provider, data)?, true);
    if songs.is_empty() && wanted.complete() {
        (songs, review) = agreeing_songs(&wanted, entries(&key.provider, data)?, false);
        // Several versions with other lengths say nothing about ours.
        if songs.len() > 1 {
            songs.clear();
        }
    }
    let bind = !review && wanted.complete() && songs.len() == 1;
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
    // A number from the files asks for no review: the store record stands
    // where no recording fits.
    let checked = wanted.clue.is_some() || wanted.by_code() || wanted.choose;
    let agreeing = |near| -> (Vec<&Value>, bool) {
        let songs = rows.iter().filter(|row| row["video"] != true).collect();
        ours(&wanted, songs, near, |row| musicbrainz_entry(row))
    };
    let numbered = wanted.isrc.is_some() && wanted.numbered();
    let (mut agreeing_rows, mut review) = agreeing(true);
    if agreeing_rows.is_empty() && numbered {
        agreeing_rows = rows
            .iter()
            .filter(|row| row["video"] != true && leads_to(&wanted, &musicbrainz_entry(row)))
            .collect();
    }
    // One recording with another length is still our song. Of several, a store
    // may know the right one, so those do not end the search.
    if agreeing_rows.is_empty() && wanted.complete() {
        (agreeing_rows, review) = agreeing(false);
        if agreeing_rows.len() != 1 || !complete {
            agreeing_rows.clear();
        }
    }
    let agreeing = agreeing_rows;
    // A store's code already names the song, so a person can still judge it.
    if agreeing.is_empty() && wanted.isrc.is_some() && !checked {
        return super::candidates::music("recording", data);
    }
    let bind = !review && agreeing.len() == 1 && complete && (wanted.complete() || numbered);
    let mut choices =
        super::candidates::music("recording", &serde_json::json!({"recordings": agreeing}))?;
    if let [only] = choices.as_mut_slice() {
        only.bind = bind;
    }
    Some(choices)
}

/// MusicBrainz often has one recording twice. When all that agree have the same
/// credit, version and length, any of them is our song: take the one that most
/// releases use.
pub(crate) fn settle(choices: &mut Vec<Choice>, data: &Value) {
    let rows: Vec<&Value> = data["recordings"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    if choices.len() < 2 || data["count"].as_u64() != Some(rows.len() as u64) {
        return;
    }
    let found: Vec<(&Value, Entry)> = choices
        .iter()
        .filter_map(|choice| {
            let id = choice.ids.get("musicbrainz")?;
            let row = rows.iter().find(|r| r["id"].as_str() == Some(id))?;
            Some((*row, musicbrainz_entry(row)))
        })
        .collect();
    let equal = found.len() == choices.len()
        && found.iter().enumerate().all(|(i, (_, a))| {
            // A title in brackets or a note can tell two takes apart.
            found[i + 1..].iter().all(|(_, b)| {
                same_song(a, b) && a.disambiguation.eq_ignore_ascii_case(&b.disambiguation)
            })
        });
    if !equal {
        return;
    }
    let used = |i: &usize| (found[*i].0["uses"].as_i64(), std::cmp::Reverse(*i));
    if let Some(best) = (0..found.len()).max_by_key(used) {
        let mut best = choices.swap_remove(best);
        best.bind = true;
        *choices = vec![best];
    }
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

/// The record of one Deezer album. Without the limit it lists 25 of its songs.
pub(crate) fn deezer_album(
    client: &reqwest::Client,
    origin: &str,
    id: &str,
) -> reqwest::RequestBuilder {
    client
        .get(format!("{origin}/album/{id}"))
        .query(&[("limit", "500")])
}

/// One search request with the artist and title, and nothing else.
pub(crate) fn request(
    client: &reqwest::Client,
    origin: &str,
    key: &SourceKey,
) -> Option<reqwest::RequestBuilder> {
    let albums = key.kind == ALBUM_KIND;
    let (_, wanted) = if albums { album(key)? } else { wanted(key)? };
    if key.provider == "deezer"
        && let Some(clue) = &wanted.clue
    {
        let path = if albums { "album" } else { "track" };
        return Some(
            client
                .get(format!("{origin}/{path}/{}", clue.deezer))
                .header(reqwest::header::USER_AGENT, CLIENT),
        );
    }
    if key.provider == "deezer"
        && wanted.by_code()
        && let Some(code) = &wanted.code
    {
        return Some(
            client
                .get(format!("{origin}/track/isrc:{code}"))
                .header(reqwest::header::USER_AGENT, CLIENT),
        );
    }
    // The same requests as for the record itself.
    if let Some(id) = &wanted.check {
        let request = match key.provider.as_str() {
            "deezer" => deezer_album(client, origin, id),
            "apple" => client.get(format!("{origin}/lookup")).query(&[
                ("id", id.as_str()),
                ("entity", "song"),
                ("limit", "200"),
            ]),
            _ => return None,
        };
        return Some(request.header(reqwest::header::USER_AGENT, CLIENT));
    }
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

/// The one search for further editions of an album: title and artist alone.
pub(crate) fn edition_search(title: &str, artist: &str) -> Result<SourceKey> {
    let wanted = Wanted::new(title, Some(artist), None);
    search_key("deezer", ALBUM_KIND, wanted.title.clone(), None, wanted)
}

pub(crate) fn album_record(id: &str) -> SourceKey {
    detail("deezer", "release", id)
}

fn detail(provider: &str, kind: &str, id: &str) -> SourceKey {
    SourceKey::new(provider, kind, id, "und")
}

/// The record that an answer by number is: the request for it would get the
/// same answer.
pub(crate) fn record(key: &SourceKey, choices: &[Choice]) -> Option<SourceKey> {
    if !matches!(key.provider.as_str(), "deezer" | "apple") {
        return None;
    }
    let (_, wanted) = album(key).or_else(|| wanted(key))?;
    if wanted.clue.is_none() && wanted.check.is_none() && !wanted.by_code() {
        return None;
    }
    let [only] = choices else {
        return None;
    };
    let kind = if key.kind == KIND {
        "recording"
    } else {
        "release"
    };
    Some(detail(&key.provider, kind, only.ids.get(&key.provider)?))
}

// A record by its number is no search, so the search switch does not count.
async fn known<'a>(db: impl sqlx::PgExecutor<'a>, provider: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT blocked_until IS DISTINCT FROM 'infinity' FROM providers WHERE provider=$1",
    )
    .bind(provider)
    .fetch_optional(db)
    .await?
    .unwrap_or(false))
}

// A store without a configured worker adapter cannot answer.
async fn enabled<'a>(db: impl sqlx::PgExecutor<'a>, provider: &str) -> Result<bool> {
    if provider == "deezer" && !deezer_search() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        // One that no worker can ask is blocked for good.
        "SELECT blocked_until IS DISTINCT FROM 'infinity' FROM providers WHERE provider=$1",
    )
    .bind(provider)
    .fetch_optional(db)
    .await?
    .unwrap_or(false))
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
        // No record fits, or several: the code from the files is asked.
        "musicbrainz"
            if key.kind == KIND
                && wanted.clue.is_none()
                && wanted.isrc.is_none()
                && wanted.duration_ms.is_some()
                && wanted.code.is_some() =>
        {
            wanted.isrc.clone_from(&wanted.code);
            wanted.choose = !choices.is_empty();
            let text = format!("isrc:{}", wanted.isrc.as_deref().unwrap_or_default());
            return Ok(Some(search_key(
                "musicbrainz",
                KIND,
                text,
                query.year,
                wanted,
            )?));
        }
        // The code names several recordings that fit. A person decides.
        "musicbrainz" if wanted.by_code() && !choices.is_empty() => return Ok(None),
        "musicbrainz" if wanted.by_code() && known(&mut *db, "deezer").await? => {
            let title = wanted.title.clone();
            return Ok(Some(search_key("deezer", KIND, title, query.year, wanted)?));
        }
        provider @ ("musicbrainz" | "deezer") if wanted.by_code() => {
            if provider == "deezer"
                && let Some(id) = bound.and_then(|only| only.ids.get("deezer"))
            {
                return Ok(Some(detail("deezer", kind, id)));
            }
            wanted.forget();
            let title = wanted.title.clone();
            // Back to what was offered.
            if std::mem::take(&mut wanted.choose) {
                return Ok(Some(search_key(
                    "musicbrainz",
                    KIND,
                    title,
                    query.year,
                    wanted,
                )?));
            }
            for store in STORES {
                if enabled(&mut *db, store).await? {
                    return Ok(Some(search_key(store, KIND, title, query.year, wanted)?));
                }
            }
            return Ok(None);
        }
        // The recording code fits none or several: back to what was offered.
        "musicbrainz" if wanted.choose => {
            wanted.choose = false;
            wanted.forget();
            let title = wanted.title.clone();
            return Ok(Some(search_key(
                "musicbrainz",
                KIND,
                title,
                query.year,
                wanted,
            )?));
        }
        // Several recordings of one song: the number's own code says which.
        "musicbrainz"
            if key.kind == KIND
                && choices.len() > 1
                && wanted.clue.is_some()
                && wanted.isrc.is_none()
                && known(&mut *db, "deezer").await? =>
        {
            wanted.choose = true;
            return Ok(Some(search_key(
                "deezer",
                KIND,
                query.query,
                query.year,
                wanted,
            )?));
        }
        "deezer" if wanted.choose => {
            let code = bound.and_then(|c| c.store.as_ref()?.isrc.clone());
            wanted.forget();
            let text = match code {
                Some(code) => {
                    wanted.isrc = Some(code.clone());
                    format!("isrc:{code}")
                }
                None => {
                    wanted.choose = false;
                    wanted.title.clone()
                }
            };
            return Ok(Some(search_key(
                "musicbrainz",
                KIND,
                text,
                query.year,
                wanted,
            )?));
        }
        // A number led here: the store record, unless one MusicBrainz record fits.
        "musicbrainz"
            if wanted.barcode.is_some()
                || wanted.isrc.is_some() && (wanted.clue.is_some() || choices.is_empty()) =>
        {
            return Ok(wanted
                .picked
                .map(|(provider, id)| detail(&provider, kind, &id)));
        }
        "musicbrainz" if choices.is_empty() => {
            // The number from the files is asked before any search.
            if wanted.clue.is_some() && known(&mut *db, "deezer").await? {
                return Ok(Some(search_key(
                    "deezer",
                    search,
                    query.query,
                    query.year,
                    wanted,
                )?));
            }
            &STORES[..]
        }
        "deezer" if wanted.clue.is_some() => {
            let found = bound.and_then(|only| Some((only, only.ids.get("deezer")?)));
            let Some((only, id)) = found else {
                // Gone or another record: search as if there were no number.
                wanted.forget();
                for store in STORES {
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
                return Ok(None);
            };
            wanted.picked = Some(("deezer".into(), id.clone()));
            let code = if let Some(barcode) = &only.barcode {
                wanted.barcode = Some(barcode.clone());
                format!("barcode:{barcode}")
            } else if let Some(isrc) = only.store.as_ref().and_then(|s| s.isrc.clone()) {
                wanted.isrc = Some(isrc.clone());
                format!("isrc:{isrc}")
            } else {
                return Ok(Some(detail("deezer", kind, id)));
            };
            return Ok(Some(search_key(
                "musicbrainz",
                search,
                code,
                query.year,
                wanted,
            )?));
        }
        provider @ ("deezer" | "apple") => {
            if key.kind == ALBUM_KIND
                && let Some(id) = bound.and_then(|c| c.ids.get(provider))
            {
                // With our own lengths, the record is read and compared first.
                if wanted.check.is_none() && !wanted.seconds.is_empty() {
                    wanted.check = Some(id.clone());
                    return Ok(Some(search_key(
                        provider,
                        ALBUM_KIND,
                        query.query,
                        query.year,
                        wanted,
                    )?));
                }
                return Ok(Some(detail(provider, kind, id)));
            }
            // Its lengths disagree: a person decides.
            if wanted.check.is_some() {
                return Ok(None);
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

#[cfg(test)]
mod tests;
