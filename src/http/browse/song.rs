//! A song's page. Saved recordings and previews both render through here, so
//! the page shows whatever is already known and fills in as details arrive:
//! the recording's own data first, then other providers' saved versions of the
//! same song, then the album's track entry, then the album itself.
use super::*;
use crate::catalog::model::{Link, Record};
use reqwest::Url;

/// Everything known about one song.
pub(super) struct Song {
    pub id: Uuid,
    pub title: String,
    pub version: Option<String>,
    pub artists: Vec<(String, Option<Uuid>)>,
    pub album: Option<(Uuid, String)>,
    pub cover: Option<String>,
    pub date: Option<String>,
    pub duration_ms: Option<i64>,
    pub genres: Vec<String>,
    pub isrcs: Vec<String>,
    musicbrainz: Option<String>,
    /// Where else to find it, one link per site.
    pub elsewhere: Vec<Url>,
    pub youtube: Option<String>,
    pub play: Option<tracks::Play>,
}

struct Saved {
    id: Uuid,
    kind: String,
    record: Record,
    links: Vec<Link>,
}

type Row = (
    Uuid,
    String,
    sqlx::types::Json<serde_json::Value>,
    sqlx::types::Json<Vec<Link>>,
);

/// Saved projections for these entities, preferring the untagged original.
/// A body that no longer matches the model is skipped rather than failing the page.
async fn saved(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<Saved>, ApiError> {
    let mut tx = crate::archive::catalog::scope(pool, ids)
        .await
        .map_err(ApiError::unavailable)?;
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT DISTINCT ON (p.entity_id) p.entity_id,e.kind,p.body,p.links FROM projection p
             JOIN entity e ON e.id=p.entity_id AND NOT e.retired
             WHERE p.entity_id=ANY($1)
             ORDER BY p.entity_id,(p.language='und') DESC,(p.language='en-US') DESC,p.language",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    drop(tx);
    Ok(rows
        .into_iter()
        .filter_map(|(id, kind, body, links)| {
            Some(Saved {
                id,
                kind,
                record: serde_json::from_value(body.0).ok()?,
                links: links.0,
            })
        })
        .collect())
}

/// An album's own cover, or its front cover from the Cover Art Archive.
fn album_cover(album: &Saved) -> Option<String> {
    cover(&album.record.artwork).or_else(|| {
        let path = match album.kind.as_str() {
            "release" => "release",
            "release_group" => "release-group",
            _ => return None,
        };
        let mbid = catalog::music::mbid(album.record.ids.get("musicbrainz")?)?;
        Some(cache::display(format!(
            "https://coverartarchive.org/{path}/{mbid}/front-500"
        )))
    })
}

fn artists(links: &[Link]) -> Vec<(String, Option<Uuid>)> {
    links
        .iter()
        .filter(|l| l.relation == "artist_credit")
        .map(|l| (l.title.clone(), l.entity_id))
        .collect()
}

fn recording(r: &Record) -> Option<&crate::catalog::model::Recording> {
    match &r.detail {
        Detail::Recording(t) => Some(t),
        _ => None,
    }
}

fn is_youtube(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("www.youtube.com" | "youtube.com" | "m.youtube.com" | "youtu.be")
    )
}

/// `record` is the saved recording, if any. `entry` is the album's track entry
/// and that album, which a preview has even when nothing else is saved.
pub(super) async fn gather(
    pool: &PgPool,
    id: Uuid,
    from: Option<Uuid>,
    nodes: &[data::Node],
    record: Option<&Record>,
    entry: Option<(&Link, Uuid, &str)>,
) -> Result<Song, ApiError> {
    let found = tracks::song(pool, id, from, nodes).await?;
    let (play, sources) = found.map(|s| (s.play, s.sources)).unwrap_or_default();
    // A shared track URL need not contain a parent. Only use an actual
    // track-list edge for the album, even if the caller supplied a hint.
    let album_id = sources
        .iter()
        .find(|s| s.entity == Some(id))
        .map(|s| s.album)
        .or_else(|| {
            entry
                .filter(|e| matches!(e.0.relation.as_str(), "track" | "store_track"))
                .map(|e| e.1)
        });
    let mut ids: Vec<Uuid> = std::iter::once(id)
        .chain(sources.iter().filter_map(|s| s.entity))
        .chain(album_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let saved = saved(pool, &ids).await?;
    let own = saved.iter().find(|s| s.id == id);
    let own_record = record.or(own.map(|s| &s.record));
    // Other providers' saved versions of this song, in the album view's order.
    let siblings: Vec<&Saved> = sources
        .iter()
        .filter_map(|s| s.entity)
        .filter(|e| *e != id && Some(*e) != album_id)
        .filter_map(|e| saved.iter().find(|s| s.id == e))
        .collect();
    let album = album_id.and_then(|a| saved.iter().find(|s| s.id == a));
    let records = || {
        own_record
            .into_iter()
            .chain(siblings.iter().map(|s| &s.record))
    };

    let title = own_record
        .map(|r| r.title.clone())
        .or_else(|| entry.map(|e| e.0.title.clone()))
        .or_else(|| siblings.first().map(|s| s.record.title.clone()))
        .unwrap_or_default();
    // Named credits link to an artist page when any saved version knows it.
    let known: Vec<(String, Option<Uuid>)> = own
        .map(|s| artists(&s.links))
        .into_iter()
        .chain(siblings.iter().map(|s| artists(&s.links)))
        .chain(album.map(|s| artists(&s.links)))
        .flatten()
        .collect();
    let mut credited = own.map(|s| artists(&s.links)).unwrap_or_default();
    if credited.is_empty() {
        credited = siblings
            .iter()
            .map(|s| artists(&s.links))
            .find(|a| !a.is_empty())
            .unwrap_or_default();
    }
    if credited.is_empty()
        && let Some((link, ..)) = entry
    {
        credited = link
            .credits
            .iter()
            .map(|c| (c.name.clone(), None))
            .collect();
    }
    if credited.is_empty() {
        credited = album.map(|s| artists(&s.links)).unwrap_or_default();
    }
    if credited.is_empty() {
        credited = nodes
            .iter()
            .filter(|n| n.depth < 0 && n.kind == "artist")
            .map(|n| (n.title.clone(), Some(n.id)))
            .collect();
    }
    for (name, entity) in &mut credited {
        if entity.is_none() {
            *entity = known
                .iter()
                .find(|(other, id)| id.is_some() && other.eq_ignore_ascii_case(name))
                .and_then(|(_, id)| *id);
        }
    }
    credited.dedup_by(|a, b| a.0 == b.0);

    let album_title = album
        .map(|s| s.record.title.clone())
        .or_else(|| entry.map(|e| e.2.to_owned()));
    let cover = records()
        .find_map(|r| cover(&r.artwork))
        .or_else(|| album.and_then(album_cover))
        .or_else(|| entry.and_then(|e| sections::link_image(e.0)));
    let date = records()
        .find_map(|r| r.date.clone())
        .or_else(|| entry.and_then(|e| e.0.date.clone()))
        .or_else(|| album.and_then(|s| s.record.date.clone()));
    let duration_ms = records()
        .find_map(|r| recording(r)?.duration_ms)
        .or_else(|| entry.and_then(|e| e.0.duration_ms));
    let genres = records()
        .map(|r| &r.genres)
        .chain(album.map(|s| &s.record.genres))
        .find(|g| !g.is_empty())
        .cloned()
        .unwrap_or_default();
    let mut isrcs: Vec<String> = records()
        .filter_map(recording)
        .flat_map(|t| t.isrcs.iter().cloned())
        .collect();
    isrcs.sort_unstable();
    isrcs.dedup();

    // Links out: each provider's page for the song on this album first, then
    // the recordings' own links. A recording can link a different edition.
    let urls: Vec<Url> = own
        .into_iter()
        .chain(siblings.iter().copied())
        .flat_map(|s| s.links.iter())
        .filter(|l| l.relation == "url")
        .filter_map(|l| outlets::web(&l.title))
        .collect();
    let mut youtube = urls.iter().find(|u| is_youtube(u)).map(|u| u.to_string());
    // Keep the matched recording visible even when it is still an album
    // reference. A sibling's recording link is not an ID claim on this song.
    let musicbrainz = own_record
        .and_then(|r| catalog::music::mbid(r.ids.get("musicbrainz")?))
        .map(|mbid| format!("https://musicbrainz.org/recording/{mbid}"))
        .or_else(|| {
            sources.iter().find_map(|s| {
                let url = s.external.as_ref()?;
                url.starts_with("https://musicbrainz.org/recording/")
                    .then(|| url.clone())
            })
        });
    let track_urls = sources
        .iter()
        .filter_map(|s| outlets::web(s.external.as_deref()?));
    let ids = records().flat_map(|r| r.ids.iter());
    let mut elsewhere = outlets::services(
        track_urls
            .chain(urls)
            .chain(outlets::from_ids("recording", ids)),
    );
    elsewhere.retain(|u| !is_youtube(u));
    // A match found for the player earlier is reused, without a new search.
    if youtube.is_none()
        && let Some(p) = &play
        && let Some((parent, track)) = p
            .youtube
            .strip_prefix("/catalog/")
            .and_then(|rest| rest.split_once("/youtube/"))
        && let (Ok(parent), Ok(track)) = (parent.parse(), track.parse())
        && let Some(v) = youtube::cached(pool, parent, track).await?
    {
        youtube = Some(format!("https://www.youtube.com/watch?v={}", v.video));
    }

    Ok(Song {
        id,
        title,
        version: own_record
            .and_then(recording)
            .and_then(|t| t.disambiguation.clone()),
        artists: credited,
        album: album_id.zip(album_title),
        cover,
        date,
        duration_ms,
        genres,
        isrcs,
        musicbrainz,
        elsewhere,
        youtube,
        play,
    })
}

fn names(s: &Song) -> String {
    s.artists
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The song's heading: cover, title, who and where from, and ways to listen.
/// `ratings` and `lookup` are the record's rating rings and a preview's lookup.
pub(super) fn hero(s: &Song, ratings: &str, lookup: &str) -> String {
    let mut out = ambient(s.cover.as_deref());
    out.push_str(r#"<article class="feature song">"#);
    if let Some(url) = &s.cover {
        write!(out, r#"<img class="scene" src="{}" alt="">"#, esc(url)).unwrap();
    }
    // The cover sits in its sleeve with the record peeking out behind it.
    write!(
        out,
        r#"<div class="sleeve">{}<span class="disc" aria-hidden="true"></span></div>"#,
        super::hero(s.cover.as_deref(), "recording", &s.title)
    )
    .unwrap();
    let mut eyebrow = String::from("Song");
    if let Some(version) = &s.version {
        write!(eyebrow, " · {}", esc(version)).unwrap();
    }
    write!(
        out,
        r#"<div class="info"><p class="eyebrow">{eyebrow}</p><h1 dir="auto">{}</h1>"#,
        esc(&s.title)
    )
    .unwrap();
    if !s.artists.is_empty() {
        let names: Vec<String> = s
            .artists
            .iter()
            .map(|(name, id)| match id {
                Some(id) => format!(r#"<a href="/catalog/{id}" dir="auto">{}</a>"#, esc(name)),
                None => format!(r#"<span dir="auto">{}</span>"#, esc(name)),
            })
            .collect();
        write!(out, r#"<p class="credited">{}</p>"#, names.join(" · ")).unwrap();
    }
    let mut byline = Vec::new();
    if let Some((id, title)) = &s.album {
        byline.push(format!(
            r#"<span class="from">From <a href="/catalog/{id}" dir="auto">{}</a></span>"#,
            esc(title)
        ));
    }
    if let Some(date) = &s.date {
        byline.push(esc(&date.chars().take(4).collect::<String>()));
    }
    if let Some(ms) = s.duration_ms {
        byline.push(duration(ms));
    }
    byline.extend(
        s.genres
            .iter()
            .take(2)
            .map(|g| genre_link(genres::Scope::Music, g)),
    );
    write!(
        out,
        r#"<div class="byline">{}</div>{ratings}{lookup}</div>"#,
        byline.join("<i></i>")
    )
    .unwrap();
    // The buttons and where to listen sit together in the bottom right corner.
    let mut actions = String::from(r#"<div class="hero-actions">"#);
    if let Some(p) = &s.play {
        let optional = |name: &str, value: Option<&str>| {
            value
                .map(|v| format!(r#" data-{name}="{}""#, esc(v)))
                .unwrap_or_default()
        };
        write!(
            actions,
            r#"<button type="button" class="action song-play js-only" data-youtube="{}"{} data-title="{}" data-artist="{}" data-href="{}"{} aria-label="Play {}">{}<span class="label">Play</span></button>"#,
            esc(&p.youtube),
            optional("preview", p.preview.as_deref()),
            esc(&p.title),
            esc(&p.artist),
            esc(&p.href),
            optional("artist-href", p.artist_href.as_deref()),
            esc(&p.title),
            icon("play")
        )
        .unwrap();
    }
    if let Some(url) = &s.youtube {
        write!(
            actions,
            r#"<a class="ghost song-youtube" href="{}" target="_blank" rel="noopener noreferrer"><svg class="glyph" aria-hidden="true"><use href="/providers.svg#site-youtube"/></svg>YouTube{}</a>"#,
            esc(url),
            icon("launch")
        )
        .unwrap();
    }
    write!(
        out,
        r#"<div class="hero-side">{actions}{}</div>{}</div></article>"#,
        outlets::share(&card(s)),
        outlets::dock("Where to listen", &outlets::row("Listen on", &s.elsewhere))
    )
    .unwrap();
    out
}

/// How the song reads when its link is shared.
pub(super) fn card(s: &Song) -> ui::Card {
    let who = names(s);
    let mut about = vec![if who.is_empty() {
        "Song".to_owned()
    } else {
        format!("Song by {who}")
    }];
    if let Some((_, album)) = &s.album {
        about.push(album.clone());
    }
    if let Some(date) = &s.date {
        about.push(date.chars().take(4).collect());
    }
    if let Some(ms) = s.duration_ms {
        about.push(duration(ms));
    }
    ui::Card {
        path: format!("/catalog/{}", s.id),
        title: if who.is_empty() {
            s.title.clone()
        } else {
            format!("{} · {who}", s.title)
        },
        description: about.join(" · "),
        image: s.cover.clone(),
        kind: "music.song",
        ..Default::default()
    }
}

pub(super) fn recording_link(out: &mut String, song: &Song) {
    if let Some(url) = &song.musicbrainz {
        write!(
            out,
            r#"<div><dt>MusicBrainz</dt><dd><a href="{}" target="_blank" rel="noopener noreferrer">Recording {}</a></dd></div>"#,
            esc(url),
            icon("launch")
        ).unwrap();
    }
}

/// The Details card for a song that is not saved yet. `ids` are the
/// identifiers the album's entry carries.
pub(super) fn facts(s: &Song, ids: &[(String, String)]) -> String {
    let mut out = format!(
        r#"<aside class="facts"><h2>{}Details</h2><dl>"#,
        icon("docs")
    );
    if let Some(date) = &s.date {
        write!(
            out,
            "<div><dt>Release date</dt><dd>{}</dd></div>",
            esc(date)
        )
        .unwrap();
    }
    if let Some(ms) = s.duration_ms {
        write!(out, "<div><dt>Duration</dt><dd>{}</dd></div>", duration(ms)).unwrap();
    }
    if !s.isrcs.is_empty() {
        write!(
            out,
            "<div><dt>ISRC</dt><dd>{}</dd></div>",
            esc(&s.isrcs.join(", "))
        )
        .unwrap();
    }
    recording_link(&mut out, s);
    if !s.genres.is_empty() {
        out.push_str(r#"<div class="wide"><dt>Genres</dt><dd class="chips">"#);
        for genre in &s.genres {
            out.push_str(&genre_link(genres::Scope::Music, genre));
        }
        out.push_str("</dd></div>");
    }
    write!(
        out,
        r#"</dl><h3>{}Identifiers</h3><dl class="ids">"#,
        icon("box")
    )
    .unwrap();
    for (scheme, value) in ids {
        write!(
            out,
            "<div><dt>{}</dt><dd>{}</dd></div>",
            esc(ui::provider(scheme)),
            esc(value)
        )
        .unwrap();
    }
    out + "</dl></aside>"
}
