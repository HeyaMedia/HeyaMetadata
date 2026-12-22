//! Text fallback for songs that only stores know. It runs after MusicBrainz
//! answered a recording search with no candidates. Every step is a normal
//! source record, so the next step follows from the key and saved choices.
//! A wrong match is worse than none.
use super::{
    candidates::{Choice, Query},
    discography::{title_key, variant},
    screen::{list, text},
};
use crate::movies::SourceKey;
use anyhow::Result;
use heya_metadata_api::StoreRecording;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use std::collections::BTreeSet;

const KIND: &str = "search_recording";
const STORES: [&str; 2] = ["deezer", "apple"];
const DURATION_MS: u64 = 3000;
// Store clocks round to seconds. Entries this close have the same length.
const SAME_MS: u64 = 1000;
const LIMIT: &str = "25";
/// Stores receive the artist and title only, under a generic client name.
const CLIENT: &str = "MetadataClient/1.0";

/// What the caller asked for. It travels in each search key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wanted {
    pub title: String,
    pub artist: Option<String>,
    pub duration_ms: Option<i64>,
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

fn wanted(key: &SourceKey) -> Option<(Query, Wanted)> {
    if key.kind != KIND || !matches!(key.provider.as_str(), "musicbrainz" | "deezer" | "apple") {
        return None;
    }
    let mut query: Query = serde_json::from_str(&key.external).ok()?;
    let wanted = query.store.take()?;
    Some((query, wanted))
}

/// True for the MusicBrainz check of a store's recording code.
pub(crate) fn isrc_check(key: &SourceKey) -> bool {
    wanted(key).is_some_and(|(_, w)| w.isrc.is_some())
}

// "(feat. X)" and "feat. X" name a credit and are not part of the title.
fn split_featured(value: &str) -> (String, String) {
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

fn agrees(wanted: &Wanted, entry: &Entry) -> bool {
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
            entry
                .duration_ms
                .is_some_and(|theirs| ours.abs_diff(theirs) <= DURATION_MS)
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

/// Keep one entry of each agreeing song. Only a single song can bind.
pub(crate) fn parse(key: &SourceKey, data: &Value) -> Option<Vec<Choice>> {
    let (_, wanted) = wanted(key)?;
    if !data["error"].is_null() || !data["errorMessage"].is_null() {
        return None;
    }
    let mut songs: Vec<Vec<Entry>> = Vec::new();
    for entry in entries(&key.provider, data)? {
        if !agrees(&wanted, &entry) {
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

/// Apply the same agreement to MusicBrainz recordings found by code.
pub(crate) fn parse_isrc(key: &SourceKey, data: &Value) -> Option<Vec<Choice>> {
    let (_, wanted) = wanted(key)?;
    let mut choices = super::candidates::music("recording", data)?;
    let mut agreeing = choices.iter().enumerate().filter(|(_, choice)| {
        list(&data["recordings"]).iter().any(|row| {
            row["id"].as_str() == choice.ids.get("musicbrainz").map(String::as_str)
                && agrees(&wanted, &musicbrainz_entry(row))
        })
    });
    if let Some((only, _)) = agreeing.next()
        && agreeing.next().is_none()
        && wanted.complete()
    {
        let mut only = choices.swap_remove(only);
        only.bind = true;
        return Some(vec![only]);
    }
    Some(choices)
}

fn musicbrainz_entry(row: &Value) -> Entry {
    Entry {
        id: String::new(),
        title: text(&row["title"]).unwrap_or_default(),
        album: String::new(),
        disambiguation: text(&row["disambiguation"]).unwrap_or_default(),
        artist: list(&row["artist-credit"])
            .iter()
            .map(|c| {
                format!(
                    "{}{}",
                    c["name"].as_str().unwrap_or_default(),
                    c["joinphrase"].as_str().unwrap_or_default()
                )
            })
            .collect(),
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
    let (_, wanted) = wanted(key)?;
    let title = split_featured(&wanted.title).0.replace('"', " ");
    let artist = wanted
        .artist
        .as_deref()
        .map(|a| split_featured(a).0.replace('"', " "));
    let request = match key.provider.as_str() {
        "deezer" => {
            let query = match artist {
                Some(artist) => format!("artist:\"{artist}\" track:\"{title}\""),
                None => format!("track:\"{title}\""),
            };
            client
                .get(format!("{origin}/search/track"))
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
                ("entity", "song"),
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
    query: String,
    year: Option<i32>,
    wanted: Wanted,
) -> Result<SourceKey> {
    let query = Query {
        query,
        year,
        imdb: false,
        store: Some(wanted),
    };
    Ok(SourceKey::new(
        provider,
        KIND,
        &serde_json::to_string(&query)?,
        "und",
    ))
}

fn detail(provider: &str, id: &str) -> SourceKey {
    SourceKey::new(provider, "recording", id, "und")
}

// A store without a configured worker adapter cannot answer.
async fn enabled<'a>(db: impl sqlx::PgExecutor<'a>, provider: &str) -> Result<bool> {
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
    let Some((query, mut wanted)) = wanted(key) else {
        return Ok(None);
    };
    let bound = match choices {
        [only] if only.bind => Some(only),
        _ => None,
    };
    let stores = match key.provider.as_str() {
        "musicbrainz" if wanted.isrc.is_some() => {
            return Ok(match bound {
                Some(only) => only
                    .ids
                    .get("musicbrainz")
                    .map(|id| detail("musicbrainz", id)),
                None if choices.is_empty() => {
                    wanted.picked.map(|(provider, id)| detail(&provider, &id))
                }
                None => None,
            });
        }
        "musicbrainz" if choices.is_empty() => &STORES[..],
        provider @ ("deezer" | "apple") => {
            if let Some(store) = bound.and_then(|c| c.store.as_ref()) {
                let Some(code) = store.isrc.clone() else {
                    return Ok(Some(detail(provider, &store.id)));
                };
                wanted.isrc = Some(code.clone());
                wanted.picked = Some((provider.into(), store.id.clone()));
                let text = format!("isrc:{code}");
                return Ok(Some(search_key("musicbrainz", text, query.year, wanted)?));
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
            return Ok(Some(search_key(store, query.query, query.year, wanted)?));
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
