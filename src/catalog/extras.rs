//! Optional, explicit enrichments. Storefront releases remain separate editions
//! until a reviewed crosswalk connects them. No preview audio or lyrics are stored.
use super::{
    lookup::positive,
    model::*,
    screen::{image, list, names, text},
};
use crate::movies::SourceKey;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

pub fn key(section: &str, kind: &str, ids: &Claims) -> Option<SourceKey> {
    if kind == "release_group" && !ids.contains_key("musicbrainz") {
        return None;
    }
    let source = match (section, kind) {
        ("spotify", "artist" | "release" | "release_group" | "recording") => {
            return Some(SourceKey::new(
                "spotify",
                kind,
                ids.get("spotify")
                    .filter(|s| super::optional::spotify_id(s))?,
                "und",
            ));
        }
        ("tidal", "artist" | "release_group" | "release") | ("openopus", "work") => section,
        ("discogs" | "apple" | "deezer", "release_group") if ids.contains_key("musicbrainz") => {
            section
        }
        ("wikidata", _) => {
            return Some(SourceKey::new(
                "wikidata",
                kind,
                ids.get("wikidata")
                    .filter(|s| super::optional::wikidata_id(s))?,
                "und",
            ));
        }
        ("discogs", "artist" | "release")
        | ("apple" | "deezer", "artist" | "release" | "recording") => section,
        ("discography" | "top_tracks" | "similar", "artist") => "deezer",
        ("lastfm", "artist") => {
            return Some(SourceKey::new(
                "lastfm",
                kind,
                ids.get("musicbrainz")?,
                "und",
            ));
        }
        ("lyrics", "recording") => {
            return Some(SourceKey::new(
                "lrclib",
                kind,
                ids.get("musicbrainz")?,
                "und",
            ));
        }
        _ => return None,
    };
    let id = ids.get(source).filter(|s| positive(s))?;
    let external = match section {
        "discography" => format!("{id}/albums"),
        "top_tracks" => format!("{id}/top"),
        "similar" => format!("{id}/related"),
        _ => id.clone(),
    };
    Some(SourceKey::new(source, kind, &external, "und"))
}

fn number_id(v: &Value) -> Option<String> {
    v.as_u64().filter(|n| *n > 0).map(|n| n.to_string())
}
fn picture(f: &mut Facts, provider: &str, kind: &str, path: &Value, meta: &Value) {
    if let Some(path) = text(path).filter(|s| s.starts_with("https://") && !s.contains('?')) {
        f.artwork.push(image(
            provider,
            if kind == "artist" { "profile" } else { "cover" },
            path,
            meta,
        ));
    }
}
fn cover(row: &Value) -> Option<String> {
    text(&row["artworkUrl100"])
        .map(|s| s.replace("/100x100bb.", "/600x600bb."))
        .or_else(|| text(&row["cover_big"]))
        .or_else(|| text(&row["cover_medium"]))
        .or_else(|| text(&row["album"]["cover_big"]))
        .or_else(|| text(&row["album"]["cover_medium"]))
        .or_else(|| text(&row["picture_medium"]))
        .filter(|s| s.starts_with("https://") && !s.contains('?'))
}

fn add_catalog_item(
    f: &mut Facts,
    row: &Value,
    scheme: &str,
    kind: &str,
    relation: &str,
) -> Option<()> {
    let (id, title, date) = if scheme == "apple" {
        let field = if kind == "recording" {
            "track"
        } else {
            "collection"
        };
        (
            number_id(&row[format!("{field}Id")])?,
            text(&row[format!("{field}Name")])?,
            text(&row["releaseDate"]),
        )
    } else {
        (
            number_id(&row["id"])?,
            text(&row["title"]).or_else(|| text(&row["name"]))?,
            text(&row["release_date"]),
        )
    };
    let mut external_ids = Claims::new();
    if kind == "recording"
        && let Some(code) = text(&row["isrc"])
    {
        external_ids.insert("isrc".into(), code);
    }
    f.links.push(Link {
        relation: relation.into(),
        title,
        external_ids,
        target: Some(Reference {
            kind: kind.into(),
            scheme: scheme.into(),
            value: id,
        }),
        date: date.and_then(|s| s.split('T').next().map(str::to_owned)),
        image: cover(row),
        duration_ms: row["trackTimeMillis"]
            .as_i64()
            .or_else(|| row["duration"].as_i64().and_then(|n| n.checked_mul(1000))),
        role: text(&row["record_type"]).or_else(|| text(&row["collectionType"])),
        position: super::screen::number(&row["trackNumber"])
            .or_else(|| super::screen::number(&row["track_position"])),
        medium: super::screen::number(&row["discNumber"])
            .or_else(|| super::screen::number(&row["disk_number"])),
        credits: text(&row["artistName"])
            .or_else(|| text(&row["artist"]["name"]))
            .map(|name| Credit {
                name,
                id: None,
                join_phrase: String::new(),
            })
            .into_iter()
            .collect(),
        ..Default::default()
    });
    Some(())
}
fn song_context(f: &mut Facts, scheme: &str, row: &Value, recording: bool) {
    let (artist, name) = if scheme == "apple" {
        (&row["artistId"], &row["artistName"])
    } else {
        (&row["artist"]["id"], &row["artist"]["name"])
    };
    if let (Some(value), Some(title)) = (number_id(artist), text(name)) {
        f.links.push(Link {
            relation: "artist_credit".into(),
            title,
            target: Some(Reference {
                kind: "artist".into(),
                scheme: scheme.into(),
                value,
            }),
            ..Default::default()
        });
    }
    if recording {
        let album = if scheme == "apple" {
            row
        } else {
            &row["album"]
        };
        if add_catalog_item(f, album, scheme, "release", "release").is_some()
            && let Some(l) = f.links.last_mut()
        {
            l.medium = None;
            l.duration_ms = None;
            l.position = None;
        }
    }
    if scheme == "deezer" {
        for credit in list(&row["contributors"]).iter().take(100) {
            let (Some(value), Some(title)) = (number_id(&credit["id"]), text(&credit["name"]))
            else {
                continue;
            };
            if f.links.iter().any(|l| {
                l.relation == "artist_credit" && l.target.as_ref().is_some_and(|t| t.value == value)
            }) {
                continue;
            }
            f.links.push(Link {
                relation: "artist_credit".into(),
                title,
                role: text(&credit["role"]),
                target: Some(Reference {
                    kind: "artist".into(),
                    scheme: "deezer".into(),
                    value,
                }),
                ..Default::default()
            });
        }
    }
}
pub fn parse(key: &SourceKey, v: &Value) -> Option<Facts> {
    let mut f = Facts::default();
    let (id, path) = key.external.split_once('/').unwrap_or((&key.external, ""));
    let artist = key.kind == "artist";
    let scheme = match key.provider.as_str() {
        "deezer" if !path.is_empty() => {
            let (kind, relation) = match path {
                "albums" => ("release", "store_release"),
                "related" => ("artist", "similar"),
                "top" => ("recording", "top_track"),
                _ => return None,
            };
            for (index, row) in v["data"].as_array()?.iter().take(100).enumerate() {
                if path == "albums"
                    && row["artist"]["id"].is_number()
                    && number_id(&row["artist"]["id"])? != id
                {
                    continue;
                }
                add_catalog_item(&mut f, row, "deezer", kind, relation)?;
                if relation == "similar" {
                    f.links.last_mut()?.position = Some(index as i32 + 1);
                }
            }
            if f.links.is_empty() {
                return None;
            }
            "deezer"
        }
        "deezer" => {
            if number_id(&v["id"])? != id {
                return None;
            }
            f.title = Some(text(&v[if artist { "name" } else { "title" }])?);
            if let Some(n) = v["nb_fan"].as_u64() {
                f.metrics.insert("deezer.fans".into(), n);
            }
            picture(
                &mut f,
                "deezer",
                &key.kind,
                &v[if artist { "picture_xl" } else { "cover_xl" }],
                v,
            );
            f.genres = names(&v["genres"]["data"], "name");
            if !artist {
                song_context(&mut f, "deezer", v, key.kind == "recording");
                f.date = text(&v["release_date"]);
                if key.kind == "recording" {
                    picture(&mut f, "deezer", "recording", &v["album"]["cover_xl"], v);
                }
            }
            f.detail = Some(match key.kind.as_str() {
                "artist" => Detail::Artist(Artist::default()),
                "release" => {
                    for (i, row) in list(&v["tracks"]["data"]).iter().take(500).enumerate() {
                        add_catalog_item(&mut f, row, "deezer", "recording", "store_track")?;
                        f.links.last_mut()?.position.get_or_insert(i as i32 + 1);
                    }
                    Detail::Release(Release {
                        barcode: text(&v["upc"]),
                        ..Default::default()
                    })
                }
                "recording" => Detail::Recording(Recording {
                    isrcs: text(&v["isrc"]).into_iter().collect(),
                    duration_ms: v["duration"].as_i64()?.checked_mul(1000),
                    ..Default::default()
                }),
                _ => return None,
            });
            "deezer"
        }
        "apple" => {
            let mut rows = v["results"].as_array()?.iter();
            let head = rows.next()?;
            let category = match key.kind.as_str() {
                "artist" => "artist",
                "recording" => "track",
                _ => "collection",
            };
            if head["wrapperType"] != category || number_id(&head[format!("{category}Id")])? != id {
                return None;
            }
            f.title = Some(text(&head[format!("{category}Name")])?);
            f.genres = text(&head["primaryGenreName"]).into_iter().collect();
            if artist {
                for row in rows.take(100) {
                    if row["wrapperType"] == "collection" && number_id(&row["artistId"])? == id {
                        add_catalog_item(&mut f, row, "apple", "release", "store_release")?;
                    }
                }
                f.detail = Some(Detail::Artist(Artist::default()));
            } else {
                f.date = text(&head["releaseDate"])
                    .map(|s| s.split('T').next().unwrap_or_default().into());
                if let Some(path) = cover(head) {
                    f.artwork.push(image("apple", "cover", path, head));
                }
                song_context(&mut f, "apple", head, category == "track");
                f.detail = Some(if category == "track" {
                    Detail::Recording(Recording {
                        duration_ms: head["trackTimeMillis"].as_i64(),
                        ..Default::default()
                    })
                } else {
                    for row in rows.take(200) {
                        if row["wrapperType"] == "track"
                            && row["kind"] == "song"
                            && number_id(&row["collectionId"]).as_deref() == Some(id)
                        {
                            add_catalog_item(&mut f, row, "apple", "recording", "store_track")?;
                        }
                    }
                    Detail::Release(Release {
                        country: text(&head["country"]),
                        barcode: text(&head["upc"]),
                        ..Default::default()
                    })
                });
            }
            "apple"
        }
        "discogs" => {
            if number_id(&v["id"])? != id {
                return None;
            }
            f.title = Some(text(&v[if artist { "name" } else { "title" }])?);
            if let Some(profile) = text(&v["profile"]) {
                let profile = discogs_text(&profile, v);
                if !profile.is_empty() {
                    f.descriptions.insert("und".into(), profile);
                }
            }
            f.aliases = super::music::strings(&v["namevariations"]);
            for member in list(&v["members"]) {
                add_catalog_item(&mut f, member, "discogs", "artist", "member")?;
            }
            for art in list(&v["images"]) {
                picture(&mut f, "discogs", &key.kind, &art["uri"], art)
            }
            f.detail = Some(if artist {
                Detail::Artist(Artist::default())
            } else {
                Detail::Release(Release {
                    country: text(&v["country"]),
                    ..Default::default()
                })
            });
            "discogs"
        }
        "lastfm" => {
            let row = &v["artist"];
            if row["mbid"] != id {
                return None;
            }
            // The text ends with an HTML link back to the page. An artist
            // without a biography has only that link.
            if let Some(summary) = text(&row["bio"]["summary"]) {
                let words = summary.split("<a href=").next().unwrap_or_default().trim();
                if !words.is_empty() {
                    f.descriptions.insert("en".into(), words.to_owned());
                }
            }
            for name in ["listeners", "playcount"] {
                if let Some(n) = text(&row["stats"][name]).and_then(|n| n.parse().ok()) {
                    f.metrics.insert(format!("lastfm.{name}"), n);
                }
            }
            f.genres = names(&row["tags"]["tag"], "name");
            if f.metrics.is_empty() && f.descriptions.is_empty() && f.genres.is_empty() {
                return None;
            }
            "musicbrainz"
        }
        _ => return None,
    };
    f.ids.insert(scheme.into(), id.to_owned());
    if key.kind == "release_group" {
        // A linked digital edition provides evidence without changing album type.
        f.detail = None;
        f.links.retain(|l| l.relation != "store_track");
    }
    Some(f)
}

#[derive(serde::Serialize)]
pub struct Song {
    track_name: String,
    artist_name: String,
    album_name: String,
    duration: i64,
}

pub async fn song(pool: &PgPool, key: &SourceKey) -> anyhow::Result<Option<Song>> {
    let facts = if super::served::ON {
        // MusicBrainz records are not copied: read this one from `mb`.
        crate::musicbrainz::facts(pool, &recording(&key.external)).await?
    } else {
        saved_recording(pool, &key.external).await?
    };
    let Some(facts) = facts else {
        return Ok(None);
    };
    // Some editions link to a recording whose own document has no releases.
    // Follow the reverse edge and require the exact MBID in the track list.
    let album = match facts.links.iter().find(|l| l.relation == "release") {
        Some(link) => Some(link.title.clone()),
        None => recording_album(pool, &key.external).await?,
    };
    let (Some(Detail::Recording(recording)), Some(track_name), Some(album_name)) =
        (facts.detail, facts.title, album)
    else {
        return Ok(None);
    };
    let Some(duration) = recording.duration_ms.filter(|ms| *ms >= 1000) else {
        return Ok(None);
    };
    let artist_name = facts
        .links
        .iter()
        .filter(|link| link.relation == "artist_credit")
        .flat_map(|link| link.credits.iter())
        .map(|credit| format!("{}{}", credit.name, credit.join_phrase))
        .collect::<String>();
    if artist_name.is_empty() {
        return Ok(None);
    }
    Ok(Some(Song {
        track_name,
        artist_name,
        album_name,
        duration: duration / 1000,
    }))
}

fn recording(mbid: &str) -> SourceKey {
    SourceKey::new("musicbrainz", "recording", mbid, "und")
}

async fn saved_recording(pool: &PgPool, mbid: &str) -> anyhow::Result<Option<super::model::Facts>> {
    let row = sqlx::query_as(
        "SELECT CASE WHEN NOT $2 OR archive_id IS NULL THEN document END,
          CASE WHEN $2 THEN archive_id END, archive_sha FROM source_record
       WHERE kind='recording' AND provider='musicbrainz' AND external=$1 AND document IS NOT NULL",
    )
    .bind(mbid)
    .bind(crate::archive::catalog_enabled())
    .fetch_optional(pool)
    .await?;
    let Some((local, id, sha)) = row else {
        return Ok(None);
    };
    super::store::source_facts(local, id, sha).await
}

/// The title of the first release, among those the catalogue links to this
/// recording, that lists it, read from `mb` in one batch.
async fn mirrored_album(pool: &PgPool, mbid: &str) -> anyhow::Result<Option<String>> {
    let releases: Vec<String> = sqlx::query_scalar(
        "SELECT r.value FROM claim c JOIN dependency d ON d.target=c.entity_id
         JOIN entity e ON e.id=d.source AND e.kind='release' AND NOT e.retired AND e.redirect IS NULL
         JOIN claim r ON r.entity_id=e.id AND r.scheme='musicbrainz'
         WHERE c.kind='recording' AND c.scheme='musicbrainz' AND c.value=$1
         ORDER BY r.value LIMIT 3",
    )
    .bind(mbid)
    .fetch_all(pool)
    .await?;
    let ids: Vec<uuid::Uuid> = releases.iter().filter_map(|v| v.parse().ok()).collect();
    let Some(mirror) = crate::musicbrainz::Mirror::published(pool).await? else {
        return Ok(None);
    };
    let documents = mirror.documents("release", &ids).await?;
    for id in ids {
        let key = SourceKey::new("musicbrainz", "release", &id.to_string(), "und");
        if let Some(release) = documents
            .get(&id)
            .and_then(|doc| super::music::normalize(&key, doc))
            && lists(&release, mbid)
        {
            return Ok(release.title);
        }
    }
    Ok(None)
}

fn lists(release: &super::model::Facts, mbid: &str) -> bool {
    release.links.iter().any(|link| {
        link.relation == "track"
            && link.target.as_ref().is_some_and(|target| {
                target.scheme == "musicbrainz" && target.kind == "recording" && target.value == mbid
            })
    })
}

async fn recording_album(pool: &PgPool, mbid: &str) -> anyhow::Result<Option<String>> {
    if super::served::ON {
        return mirrored_album(pool, mbid).await;
    }
    let rows = sqlx::query_as(
        "SELECT CASE WHEN NOT $2 OR s.archive_id IS NULL THEN s.document END,
                CASE WHEN $2 THEN s.archive_id END, s.archive_sha
         FROM claim c JOIN dependency d ON d.target=c.entity_id
         JOIN entity e ON e.id=d.source AND e.kind='release' AND NOT e.retired AND e.redirect IS NULL
         JOIN source_record s ON s.entity_id=e.id AND s.kind='release' AND s.provider='musicbrainz'
         WHERE c.kind='recording' AND c.scheme='musicbrainz' AND c.value=$1
           AND s.state='ready' AND s.document IS NOT NULL
         ORDER BY s.external LIMIT 3",
    )
    .bind(mbid)
    .bind(crate::archive::catalog_enabled())
    .fetch_all(pool)
    .await?;
    for (local, id, sha) in rows {
        if let Some(release) = super::store::source_facts(local, id, sha).await?
            && lists(&release, mbid)
        {
            return Ok(release.title);
        }
    }
    Ok(None)
}

impl Song {
    /// The entry of this song holds no lyrics.
    pub fn empty(&self, v: &Value) -> bool {
        self.names(v)
            && v["instrumental"] == false
            && text(&v["plainLyrics"]).is_none()
            && text(&v["syncedLyrics"]).is_none()
    }

    /// LRCLIB spells names in its own case and punctuation, for example
    /// `A; B` for `A & B`.
    fn names(&self, v: &Value) -> bool {
        let fold = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        };
        [
            ("trackName", &self.track_name),
            ("artistName", &self.artist_name),
            ("albumName", &self.album_name),
        ]
        .into_iter()
        .all(|(field, wanted)| {
            v[field].as_str().is_some_and(|got| {
                got == wanted.as_str() || !fold(wanted).is_empty() && fold(got) == fold(wanted)
            })
        })
    }

    pub fn parse(&self, key: &SourceKey, v: &Value) -> Option<Facts> {
        if !self.names(v) || (v["duration"].as_f64()? - self.duration as f64).abs() > 2.0 {
            return None;
        }
        let mut f = Facts::default();
        f.ids.insert("musicbrainz".into(), key.external.clone());
        let hash = |name: &str| text(&v[name]).map(|s| hex::encode(Sha256::digest(s.as_bytes())));
        let lyrics = Lyrics {
            id: number_id(&v["id"])?,
            plain_sha256: hash("plainLyrics"),
            synced_sha256: hash("syncedLyrics"),
            instrumental: v["instrumental"].as_bool()?,
        };
        if !lyrics.instrumental && lyrics.plain_sha256.is_none() && lyrics.synced_sha256.is_none() {
            return None;
        }
        f.lyrics = Some(lyrics);
        Some(f)
    }
}

/// A Discogs text without its markup. A link by number takes its name from the
/// artist's own lists. A sentence that links to a name we lack is left out.
fn discogs_text(text: &str, artist: &Value) -> String {
    let name = |id: &str| {
        ["groups", "members", "aliases"]
            .iter()
            .flat_map(|key| list(&artist[*key]))
            .find(|row| number_id(&row["id"]).is_some_and(|found| found.to_string() == id))
            .and_then(|row| super::screen::text(&row["name"]))
    };
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut kept = String::new();
        for sentence in line.split_inclusive(". ") {
            if let Some(plain) = discogs_sentence(sentence, &name) {
                kept.push_str(&plain);
            }
        }
        lines.push(kept.trim_end().to_owned());
    }
    lines.join("\n").trim().to_owned()
}

fn discogs_sentence(text: &str, name: &impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        plain.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find(']') else { break };
        let tag = &rest[1..close];
        let lower = tag.to_ascii_lowercase();
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if matches!(
            lower.trim_start_matches('/'),
            "b" | "i" | "u" | "s" | "url" | "quote"
        ) || lower.starts_with("url=")
        {
            // Only the tag goes, its text stays.
        } else if let Some(link) = tag
            .strip_prefix(['a', 'l', 'r', 'm', 'g'])
            .filter(|link| link.starts_with('=') || digits(link))
        {
            let link = link.trim_start_matches('=');
            let known = if digits(link) {
                name(link).filter(|_| tag.starts_with('a'))?
            } else {
                link.to_owned()
            };
            plain.push_str(numbered(&known));
        } else {
            plain.push_str(&rest[..=close]);
        }
        rest = &rest[close + 1..];
    }
    plain.push_str(rest);
    Some(plain)
}

/// Discogs tells namesakes apart by a number, as in "Avalon (2)".
fn numbered(name: &str) -> &str {
    name.strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(name, |(name, _)| name)
}
