//! The page behind a link that somebody sent: one card with the picture, the
//! name and the ways to listen. It is made for a phone and for people who do
//! not know Heya. Songs, albums and artists have a card; other records lead to
//! their page in the catalogue. Nothing on it tells who shared the link.
mod picture;

use super::*;
use crate::catalog::model::Link;
use axum::response::{IntoResponse, Redirect};
use reqwest::Url;

/// So many other albums stand below the card.
const MORE: usize = 4;

struct Shared {
    id: Uuid,
    kind: &'static str,
    title: String,
    by: String,
    /// Such as the album, the year and the length.
    facts: Vec<String>,
    cover: Option<String>,
    listen: Vec<Url>,
    /// The ID of the video on YouTube, or where to ask for it.
    video: Option<String>,
    find: Option<String>,
    more: Vec<song::Tile>,
}

/// The record of this ID: ours, the one it became part of, or the song, album
/// or artist that has it at MusicBrainz.
async fn find(pool: &PgPool, id: Uuid) -> Result<Option<catalog::lookup::Item>, ApiError> {
    let mut conn = pool.acquire().await.map_err(ApiError::unavailable)?;
    if let Some(found) = catalog::lookup::record(&mut conn, id)
        .await
        .map_err(ApiError::unavailable)?
    {
        return Ok(Some(found));
    }
    let ours: Option<Uuid> = sqlx::query_scalar(
        "SELECT i.uuid FROM external_ids e JOIN items i ON i.id=e.item_id
         WHERE e.provider='musicbrainz' AND e.value=$1
           AND e.kind IN ('song','album','release','artist')
         ORDER BY array_position(ARRAY['song','album','release','artist'],e.kind::text) LIMIT 1",
    )
    .bind(id.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(ApiError::unavailable)?;
    match ours {
        Some(ours) => catalog::lookup::record(&mut conn, ours)
            .await
            .map_err(ApiError::unavailable),
        None => Ok(None),
    }
}

async fn gather(pool: &PgPool, found: &catalog::lookup::Item) -> Result<Option<Shared>, ApiError> {
    let wanted = [found.id];
    let (records, nodes) = tokio::try_join!(
        catalog::read::records(pool, &wanted, "en-US"),
        data::family(pool, found.uuid, None),
    )
    .map_err(ApiError::unavailable)?;
    let Some(stored) = records.into_iter().next() else {
        return Ok(None);
    };
    let (r, links, id) = (&stored.record, &stored.links, found.uuid);
    let year = |date: &Option<String>| date.as_ref().map(|d| d.chars().take(4).collect::<String>());
    let urls = || {
        links
            .iter()
            .filter(|l| l.relation == "url")
            .filter_map(|l| outlets::web(&l.title))
    };
    let credited = |links: &[Link]| {
        links
            .iter()
            .filter(|l| l.relation == "artist_credit")
            .map(|l| (l.title.clone(), l.entity_id))
            .collect::<Vec<_>>()
    };
    let names = |of: &[(String, Option<Uuid>)]| {
        let names: Vec<&str> = of.iter().map(|(name, _)| name.as_str()).collect();
        names.join(", ")
    };
    let mut album = None;
    let (artist, mut shared) = match &r.detail {
        Detail::Recording(_) => {
            let s = song::gather(pool, id, None, &nodes, r).await?;
            album = s.album.as_ref().map(|(id, _)| *id);
            let mut facts: Vec<String> = s.album.iter().map(|(_, title)| title.clone()).collect();
            facts.extend(year(&s.date));
            facts.extend(s.duration_ms.map(duration));
            let video = s.youtube.as_deref().and_then(video_id);
            (
                s.artists.iter().find_map(|(_, id)| *id),
                Shared {
                    id,
                    kind: "song",
                    by: names(&s.artists),
                    facts,
                    find: s.play.filter(|_| video.is_none()).map(|p| p.youtube),
                    video,
                    title: s.title,
                    cover: s.cover,
                    listen: s.elsewhere,
                    more: Vec::new(),
                },
            )
        }
        Detail::Release(_) | Detail::ReleaseGroup(_) => {
            album = Some(id);
            let by = credited(links);
            let kind = if matches!(r.detail, Detail::Release(_)) {
                "release"
            } else {
                "release_group"
            };
            let editions = outlets::editions(pool, &nodes, id).await?;
            (
                by.iter().find_map(|(_, id)| *id),
                Shared {
                    id,
                    kind: "album",
                    title: r.title.clone(),
                    by: names(&by),
                    facts: year(&r.date)
                        .into_iter()
                        .chain(summary(&r.detail))
                        .collect(),
                    cover: song::front(r, kind),
                    listen: outlets::services(
                        urls()
                            .chain(outlets::from_ids(kind, r.ids.iter()))
                            .chain(editions),
                    ),
                    video: None,
                    find: None,
                    more: Vec::new(),
                },
            )
        }
        Detail::Artist(_) => (
            Some(id),
            Shared {
                id,
                kind: "artist",
                title: r.title.clone(),
                by: String::new(),
                facts: summary(&r.detail)
                    .into_iter()
                    .chain(r.genres.iter().take(2).cloned())
                    .collect(),
                cover: cover(&r.artwork),
                listen: outlets::services(urls().chain(outlets::from_ids("artist", r.ids.iter()))),
                video: None,
                find: None,
                more: Vec::new(),
            },
        ),
        _ => return Ok(None),
    };
    if let Some(artist) = artist.filter(|a| *a != catalog::music::VARIOUS_ARTISTS) {
        shared.more = more(pool, artist, album).await?;
    }
    Ok(Some(shared))
}

/// Other albums by the artist, the newest first.
async fn more(
    pool: &PgPool,
    artist: Uuid,
    except: Option<Uuid>,
) -> Result<Vec<song::Tile>, ApiError> {
    let Some(all) = catalog::discography::read(pool, artist)
        .await
        .map_err(ApiError::unavailable)?
    else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    // Albums first, then what else there is.
    for whole in [true, false] {
        for item in &all.items {
            let own = |l: &Link| l.entity_id.is_some() && l.entity_id == except;
            if (item.category == "album") == whole
                && !item.versions.iter().any(own)
                && let Some(id) = item.versions.iter().find_map(|l| l.entity_id)
                && ids.len() < MORE * 2
            {
                ids.push(id);
            }
        }
    }
    let mut tiles = song::tiles(pool, &ids).await?;
    // One without a cover would only leave a hole.
    tiles.retain(|t| t.cover.is_some());
    tiles.truncate(MORE);
    Ok(tiles)
}

/// The video in an address of YouTube.
fn video_id(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let id = if url.host_str() == Some("youtu.be") {
        url.path().trim_matches('/').to_owned()
    } else {
        url.query_pairs()
            .find(|(key, _)| key == "v")?
            .1
            .into_owned()
    };
    crate::movies::video::valid_id(&id).then_some(id)
}

impl Shared {
    fn heading(&self) -> String {
        if self.by.is_empty() {
            self.title.clone()
        } else {
            format!("{} – {}", self.title, self.by)
        }
    }

    fn page(&self) -> Html<String> {
        let title = esc(&self.title);
        let mut art = match &self.cover {
            Some(url) => format!(
                r#"<img class="cover" src="{}" alt="" width="512" height="512" fetchpriority="high">"#,
                esc(url)
            ),
            None => format!(r#"<span class="cover none">{}</span>"#, icon("music")),
        };
        let watch = |id: &str| format!("https://www.youtube.com/watch?v={id}");
        if self.kind == "song" {
            let known = match (&self.video, &self.find) {
                (Some(id), _) => format!(r#" href="{}" data-video="{}""#, watch(id), esc(id)),
                (None, Some(find)) => format!(r#" hidden data-find="{}""#, esc(find)),
                (None, None) => String::new(),
            };
            if !known.is_empty() {
                write!(
                    art,
                    r#"<a class="play"{known} target="_blank" rel="noopener" aria-label="Play {title}">{}</a>"#,
                    icon("play")
                )
                .unwrap();
            }
        }
        let backdrop = self
            .cover
            .as_ref()
            .map(|url| {
                format!(
                    r#"<img class="backdrop" src="{}" alt="" aria-hidden="true">"#,
                    esc(url)
                )
            })
            .unwrap_or_default();
        let mut out = format!(
            r#"{backdrop}<main class="card" data-kind="{}"><div class="art">{art}</div><div class="text"><h1 dir="auto">{title}</h1>"#,
            self.kind
        );
        if !self.by.is_empty() {
            write!(out, r#"<p class="by" dir="auto">{}</p>"#, esc(&self.by)).unwrap();
        }
        if !self.facts.is_empty() {
            let facts: Vec<String> = self
                .facts
                .iter()
                .map(|f| format!("<span dir=\"auto\">{}</span>", esc(f)))
                .collect();
            write!(out, r#"<p class="facts">{}</p>"#, facts.join("")).unwrap();
        }
        out.push_str(r#"<p class="said" role="status"></p>"#);
        let mut listen: Vec<Url> = self.listen.clone();
        if let Some(url) = self
            .video
            .as_deref()
            .and_then(|id| outlets::web(&watch(id)))
        {
            listen.push(url);
        }
        if !listen.is_empty() {
            out.push_str(r#"<h2>Open in</h2><ul class="outlets">"#);
            for url in &listen {
                let (mark, name) = sites::mark(url);
                let name = name.unwrap_or_else(|| url.host_str().unwrap_or_default());
                write!(
                    out,
                    r#"<li><a href="{}" target="_blank" rel="noopener noreferrer">{mark}{}</a></li>"#,
                    esc(url.as_str()),
                    esc(name)
                )
                .unwrap();
            }
            out.push_str("</ul>");
        }
        out.push_str("</div>");
        if !self.more.is_empty() {
            let who = if self.by.is_empty() {
                &self.title
            } else {
                &self.by
            };
            write!(
                out,
                r#"<section class="more"><h2>More by <span dir="auto">{}</span></h2><ul>"#,
                esc(who)
            )
            .unwrap();
            for t in &self.more {
                write!(
                    out,
                    r#"<li><a href="/share/{}"><img src="{}" alt="" loading="lazy" width="256" height="256"><span dir="auto">{}</span></a></li>"#,
                    t.id,
                    esc(t.cover.as_deref().unwrap_or_default()),
                    esc(&t.title)
                )
                .unwrap();
            }
            out.push_str("</ul></section>");
        }
        out.push_str("</main>");
        layout(&self.heading(), &self.head(), &out)
    }

    /// What a chat draws from the link.
    fn head(&self) -> String {
        let url = esc(&ui::public(&format!("/share/{}", self.id)));
        let title = esc(&self.heading());
        let about = match self.kind {
            "song" => "Listen to the song.",
            "album" => "Listen to the album.",
            _ => "Listen to the music.",
        };
        let facts = esc(&self
            .facts
            .iter()
            .cloned()
            .chain([about.into()])
            .collect::<Vec<_>>()
            .join(" · "));
        let kind = match self.kind {
            "song" => "music.song",
            "album" => "music.album",
            _ => "profile",
        };
        format!(
            r#"<meta name="description" content="{facts}">
<meta property="og:site_name" content="Heya">
<meta property="og:type" content="{kind}">
<meta property="og:url" content="{url}">
<meta property="og:title" content="{title}">
<meta property="og:description" content="{facts}">
<meta property="og:image" content="{url}/preview.jpg">
<meta property="og:image:type" content="image/jpeg">
<meta property="og:image:width" content="{}">
<meta property="og:image:height" content="{}">
<meta property="og:image:alt" content="{title}">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="{title}">
<meta name="twitter:description" content="{facts}">
<meta name="twitter:image" content="{url}/preview.jpg">
"#,
            picture::WIDTH,
            picture::HEIGHT
        )
    }
}

/// `noindex` stands in the page, so that a proxy may still hold it.
fn layout(title: &str, head: &str, content: &str) -> Html<String> {
    Html(format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>{}</title>
<meta name="robots" content="noindex">
<meta name="color-scheme" content="light dark">
{head}<link rel="icon" href="/mark.svg">
<link rel="stylesheet" href="/share.css">
<script src="/share.js" defer></script>
</head>
<body>
{content}
<footer><a href="/"><img src="/mark.svg" alt="" width="20" height="20"><span><b>Heya</b> plays the music and films that you own, from your own computer.</span></a></footer>
</body>
</html>
"#,
        esc(title)
    ))
}

/// A link that leads nowhere is no fault of the one who follows it.
fn unknown() -> Response {
    let page = layout(
        "Nothing behind this link",
        "",
        &format!(
            r#"<main class="card lost"><div class="art"><span class="cover none">{}</span></div><div class="text"><h1>Nothing behind this link</h1><p class="by">We do not know this song. Perhaps a part of the link is missing. Ask for it once more?</p></div></main>"#,
            icon("music")
        ),
    );
    (StatusCode::NOT_FOUND, page).into_response()
}

pub(super) async fn page(
    State(pool): State<PgPool>,
    Path(requested): Path<String>,
    req: Request,
) -> Result<Response, ApiError> {
    let (who, may_ask) = (visitor(&req), record::may_ask(req.headers()));
    let Ok(requested) = Uuid::parse_str(requested.trim()) else {
        return Ok(unknown());
    };
    let Some(found) = find(&pool, requested).await? else {
        return Ok(unknown());
    };
    if found.uuid != requested {
        return Ok(Redirect::permanent(&format!("/share/{}", found.uuid)).into_response());
    }
    let found = record::fetched(&pool, found, &who, may_ask).await?;
    if !matches!(found.kind.as_str(), "song" | "album" | "release" | "artist") {
        return Ok(Redirect::temporary(&format!("/catalog/{}", found.uuid)).into_response());
    }
    if !found.published {
        // It is still being looked up, and nobody should keep it like this.
        changing();
    }
    Ok(match gather(&pool, &found).await? {
        Some(shared) => shared.page().into_response(),
        None => unknown(),
    })
}

/// The picture that a chat shows with the link.
pub(super) async fn preview(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let bytes = match picture::kept(id) {
        Some(bytes) => bytes,
        None => {
            let found = find(&pool, id).await?.ok_or_else(missing)?;
            let shared = gather(&pool, &found).await?.ok_or_else(missing)?;
            let cover = match &shared.cover {
                Some(url) => cache::picture(url).await,
                None => None,
            };
            // Without its cover it is made anew the next time.
            let whole = cover.is_some() || shared.cover.is_none();
            picture::draw(
                id,
                picture::Words {
                    title: shared.title,
                    by: shared.by,
                    facts: shared.facts.join("  ·  "),
                },
                cover,
                whole,
            )
            .await
            .map_err(ApiError::unavailable)?
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_video_is_read_from_an_address() {
        let id = |url| super::video_id(url);
        let ours = Some("abcdefghij0".to_owned());
        assert_eq!(id("https://www.youtube.com/watch?v=abcdefghij0&t=3"), ours);
        assert_eq!(id("https://youtu.be/abcdefghij0"), ours);
        assert_eq!(id("https://www.youtube.com/channel/abc"), None);
        assert_eq!(id("https://youtu.be/\"><script>"), None);
    }
}
