//! The page behind a link that somebody sent: one card with the picture, the
//! name and the ways to listen. It is made for a phone and for people who do
//! not know Heya. Music, films and series have a card; other records lead to
//! their page in the catalogue. Nothing on it tells who shared the link.
mod colors;
mod deezer;
mod picture;
mod read;
mod screen;

use super::*;
use axum::response::{IntoResponse, Redirect};
use read::{Shape, Shared, gather};
use reqwest::Url;
pub(super) use {colors::style as colors, deezer::request as deezer};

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

/// Words that lead to a record in the catalogue.
fn leads(id: Option<Uuid>, words: &str) -> String {
    match id {
        Some(id) => format!(r#"<a href="/catalog/{id}">{words}</a>"#),
        None => words.to_owned(),
    }
}

impl Shared {
    fn screen(&self) -> bool {
        self.shape != Shape::Square
    }

    fn heading(&self) -> String {
        if self.by.is_empty() {
            self.title.clone()
        } else if self.screen() {
            format!("{} · {}", self.by, self.title)
        } else {
            format!("{} – {}", self.title, self.by)
        }
    }

    /// Where to look for it at the services that we have no link for.
    fn search(&self, listen: &[(Url, bool)]) -> Vec<Url> {
        let words = format!("{} {}", self.by, self.title);
        [
            ("Spotify", "https://open.spotify.com/search/"),
            ("Apple Music", "https://music.apple.com/search?term="),
            ("YouTube Music", "https://music.youtube.com/search?q="),
            ("Deezer", "https://www.deezer.com/search/"),
            ("TIDAL", "https://tidal.com/search?q="),
        ]
        .into_iter()
        .filter(|(name, _)| {
            !listen
                .iter()
                .any(|(url, _)| sites::mark(url).1 == Some(*name))
        })
        .filter_map(|(_, start)| {
            let mut url = Url::parse(start).ok()?;
            if url.query().is_some() {
                let key = url.query_pairs().next()?.0.into_owned();
                url.query_pairs_mut()
                    .clear()
                    .append_pair(&key, words.trim());
            } else {
                // A name may contain a slash or a question mark.
                url.path_segments_mut()
                    .ok()?
                    .pop_if_empty()
                    .push(words.trim());
            }
            Some(url)
        })
        .collect()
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
        if self.kind == "song" || self.video.is_some() {
            let what = if self.screen() { "the trailer of " } else { "" };
            let known = match (&self.video, &self.find) {
                (Some(id), _) => format!(r#" href="{}" data-video="{}""#, watch(id), esc(id)),
                (None, Some(find)) => format!(r#" hidden data-find="{}""#, esc(find)),
                (None, None) => String::new(),
            };
            if !known.is_empty() {
                write!(
                    art,
                    r#"<a class="play"{known} target="_blank" rel="noopener" aria-label="Play {what}{title}">{}</a>"#,
                    icon("play")
                )
                .unwrap();
            }
        }
        let backdrop = self
            .backdrop
            .as_ref()
            .or(self.cover.as_ref())
            .map(|url| {
                format!(
                    r#"<img class="backdrop" src="{}" alt="" aria-hidden="true">"#,
                    esc(url)
                )
            })
            .unwrap_or_default();
        let mut out = format!(
            r#"{backdrop}<main class="card {}" data-kind="{}"><div class="art">{art}</div><div class="text"><h1 dir="auto">{title}</h1>"#,
            self.shape.name(),
            self.kind
        );
        if !self.by.is_empty() {
            let by = if self.names.is_empty() {
                esc(&self.by)
            } else {
                self.names
                    .iter()
                    .map(|n| leads(n.id, &esc(&n.name)) + &esc(&n.join))
                    .collect()
            };
            write!(out, r#"<p class="by" dir="auto">{by}</p>"#).unwrap();
        }
        if !self.facts.is_empty() {
            let facts: Vec<String> = self
                .facts
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let to = self.album.filter(|_| i == 0);
                    format!("<span dir=\"auto\">{}</span>", leads(to, &esc(f)))
                })
                .collect();
            write!(out, r#"<p class="facts">{}</p>"#, facts.join("")).unwrap();
        }
        out.push_str(r#"<p class="said" role="status"></p>"#);
        if let Some(about) = &self.about {
            // Whoever gets an episode sent may not have seen the ones before.
            let spoils = matches!(self.kind, "episode" | "season");
            let about = format!(r#"<p dir="auto">{}</p>"#, esc(about));
            if spoils {
                write!(
                    out,
                    r#"<details class="about"><summary>What happens</summary>{about}</details>"#
                )
                .unwrap();
            } else {
                write!(out, r#"<div class="about">{about}</div>"#).unwrap();
            }
        }
        if !self.markets.is_empty() {
            // The script gives the countries their names.
            out.push_str(r#"<form class="where"><h2><label for="region">Where to watch in</label></h2><select id="region" name="region">"#);
            let here = Some(&self.region).filter(|r| !self.markets.contains(r));
            for code in here.into_iter().chain(&self.markets) {
                let chosen = if *code == self.region {
                    " selected"
                } else {
                    ""
                };
                write!(out, "<option{chosen}>{}</option>", esc(code)).unwrap();
            }
            out.push_str("</select><noscript><button>Show</button></noscript></form>");
            if self.offers.is_empty() {
                out.push_str(r#"<p class="credit">We know no service that has it there.</p>"#);
            }
        }
        if !self.offers.is_empty() {
            out.push_str(r#"<ul class="outlets watch">"#);
            for offer in &self.offers {
                let how = match offer.kind {
                    "free" => "free",
                    "ads" => "with ads",
                    "rent" => "rent",
                    "buy" => "buy",
                    _ => "",
                };
                let logo = offer.logo.as_ref().map(|url| {
                    format!(
                        r#"<img src="{}" alt="" width="26" height="26" loading="lazy">"#,
                        esc(url)
                    )
                });
                write!(
                    out,
                    r#"<li><a href="{}" target="_blank" rel="noopener noreferrer">{}<span>{} <small>{how}</small></span></a></li>"#,
                    esc(&offer.url),
                    logo.unwrap_or_default(),
                    esc(&offer.name)
                )
                .unwrap();
            }
            out.push_str(r#"</ul><p class="credit">By <a href="https://www.justwatch.com/" target="_blank" rel="noopener noreferrer">JustWatch</a></p>"#);
        }
        let video = self
            .video
            .as_deref()
            .filter(|_| !self.screen())
            .and_then(|id| outlets::web(&watch(id)))
            .map(|url| (url, false));
        let listen: Vec<(Url, bool)> = self.listen.iter().cloned().chain(video).collect();
        let search = if self.screen() {
            Vec::new()
        } else {
            self.search(&listen)
        };
        let buttons: Vec<(&Url, &str)> = listen
            .iter()
            .map(|(url, album)| (url, if *album { " <small>album</small>" } else { "" }))
            .chain(search.iter().map(|url| (url, " <small>search</small>")))
            .collect();
        if !buttons.is_empty() {
            let ask = match &self.ask {
                Some(ask) => format!(r#" data-ask="{}""#, esc(ask)),
                None => String::new(),
            };
            write!(out, r#"<h2>Open in</h2><ul class="outlets"{ask}>"#).unwrap();
            for (url, what) in buttons {
                let (mark, name) = sites::mark(url);
                let name = name.unwrap_or_else(|| url.host_str().unwrap_or_default());
                write!(
                    out,
                    r#"<li><a href="{}" target="_blank" rel="noopener noreferrer">{mark}<span>{}{what}</span></a></li>"#,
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
                    esc(&t.cover().unwrap_or_default()),
                    esc(&t.title)
                )
                .unwrap();
            }
            out.push_str("</ul></section>");
        }
        // At the end, so that nothing above waits for the picture to be read.
        write!(
            out,
            r#"</main><link rel="stylesheet" href="/share/{}/colors.css?v={:x}">"#,
            self.id,
            colors::VERSION
        )
        .unwrap();
        layout(&self.heading(), &self.head(), &out)
    }

    /// What a chat draws from the link.
    fn head(&self) -> String {
        let url = esc(&ui::public(&format!("/share/{}", self.id)));
        let title = esc(&self.heading());
        let about = match self.kind {
            "song" => "Listen to the song.",
            "album" => "Listen to the album.",
            "film" | "series" | "season" | "episode" if self.video.is_some() => {
                "Watch the trailer."
            }
            "film" | "series" | "season" | "episode" => "",
            _ => "Listen to the music.",
        };
        let facts = esc(&self
            .facts
            .iter()
            .cloned()
            .chain((!about.is_empty()).then(|| about.into()))
            .collect::<Vec<_>>()
            .join(" · "));
        let kind = match self.kind {
            "song" => "music.song",
            "album" => "music.album",
            "film" => "video.movie",
            "series" | "season" => "video.tv_show",
            "episode" => "video.episode",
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

/// The style and the script belong to one version of the page, but caches keep
/// them for hours. So their addresses change with their content.
const fn version(bytes: &[u8]) -> u64 {
    let (mut hash, mut i) = (0xcbf2_9ce4_8422_2325_u64, 0);
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u64).wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}
const STYLE: u64 = version(include_bytes!("../share.css"));
const SCRIPT: u64 = version(include_bytes!("../share.js"));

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
<link rel="stylesheet" href="/share.css?v={STYLE:x}">
<script src="/share.js?v={SCRIPT:x}" defer></script>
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
    let region =
        axum::extract::Query::<std::collections::HashMap<String, String>>::try_from_uri(req.uri())
            .ok()
            .and_then(|query| outlets::chosen(query.get("region").map(String::as_str)))
            .unwrap_or_else(|| outlets::country(req.headers()));
    let found = record::fetched(&pool, found, &who, may_ask).await?;
    if !matches!(
        found.kind.as_str(),
        "song" | "album" | "release" | "artist" | "movie" | "show" | "season" | "episode"
    ) {
        return Ok(Redirect::temporary(&format!("/catalog/{}", found.uuid)).into_response());
    }
    Ok(match gather(&pool, &found, &region, true).await? {
        Some(shared) => {
            if !found.published || shared.find.is_some() || !shared.markets.is_empty() {
                // More of it is being looked up, or it is for one country. Nobody
                // should keep it like this.
                changing();
            }
            shared.page().into_response()
        }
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
            let shared = gather(&pool, &found, "US", false)
                .await?
                .ok_or_else(missing)?;
            let fetch = async |url: &Option<String>| match url {
                Some(url) => cache::picture(url).await,
                None => None,
            };
            let (cover, behind) = tokio::join!(fetch(&shared.cover), fetch(&shared.backdrop));
            // Without its cover it is made anew the next time.
            let whole = cover.is_some() || shared.cover.is_none();
            picture::draw(
                id,
                picture::Words {
                    title: shared.title,
                    by: shared.by,
                    facts: shared.facts.join("  ·  "),
                },
                picture::Art {
                    cover,
                    behind,
                    shape: shared.shape,
                },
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
