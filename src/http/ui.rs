//! Shared page chrome. Dynamic provider text is always escaped.
use axum::response::Html;
use std::fmt::Write;

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
pub fn icon(name: &str) -> String {
    format!(r#"<svg class="icon" aria-hidden="true"><use href="/icons.svg#{name}"/></svg>"#)
}
pub fn active(on: bool) -> &'static str {
    if on { r#" aria-current="page""# } else { "" }
}
pub fn page(title: &str, area: &str, query: &str, content: String) -> Html<String> {
    page_with_dock(title, area, query, "", content)
}
/// A record page pins its own bar of pages and section shortcuts under the masthead.
pub fn page_with_dock(
    title: &str,
    area: &str,
    query: &str,
    dock: &str,
    content: String,
) -> Html<String> {
    page_with_card(title, area, query, dock, None, content)
}

/// The public site's address for a path. Heya shares these links, so they
/// point at the public catalogue rather than wherever this server runs.
pub fn public(path: &str) -> String {
    if path.starts_with("https://") || path.starts_with("http://") {
        return path.to_owned();
    }
    format!("{}{path}", public_base())
}

/// The public site's scheme, host and port, as browsers send it in `Origin`.
pub fn public_origin() -> &'static str {
    static ORIGIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ORIGIN.get_or_init(|| {
        let base = public_base();
        let host = base.find("://").map_or(0, |i| i + 3);
        base[..base[host..].find('/').map_or(base.len(), |i| host + i)].to_owned()
    })
}

fn public_base() -> &'static str {
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        std::env::var("HEYA_METADATA_PUBLIC_URL")
            .ok()
            .map(|url| url.trim_end_matches('/').to_owned())
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            .unwrap_or_else(|| "https://heya.media".into())
    })
}

/// How a page appears when its link is shared or found: its public address,
/// the preview card that chat apps and social sites draw from it, and what
/// search engines read about it.
#[derive(Default)]
pub struct Card {
    pub path: String,
    pub title: String,
    pub description: String,
    pub image: Option<String>,
    /// The Open Graph type, such as music.song or video.movie.
    pub kind: &'static str,
    /// The page's language as an `hreflang` value. English when absent.
    pub language: Option<String>,
    /// The same page in each saved language: its `hreflang` value and path.
    /// The first is the default for every other language.
    pub alternates: Vec<(String, String)>,
    /// What the page describes, as schema.org JSON-LD.
    pub data: Option<serde_json::Value>,
}

impl Card {
    /// A page that describes itself in words only.
    pub fn plain(
        path: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            title: title.into(),
            description: description.into(),
            kind: "website",
            ..Self::default()
        }
    }
    pub fn url(&self) -> String {
        public(&self.path)
    }
    fn head(&self) -> String {
        let url = esc(&self.url());
        let title = esc(&self.title);
        let description = esc(&self.description);
        let mut out = format!(
            r#"<link rel="canonical" href="{url}">
  <meta name="description" content="{description}">
  <meta property="og:site_name" content="Heya">
  <meta property="og:type" content="{}">
  <meta property="og:url" content="{url}">
  <meta property="og:title" content="{title}">
  <meta property="og:description" content="{description}">
  <meta name="twitter:card" content="{}">"#,
            self.kind,
            // Films, shows and our own pages share a wide picture. Music and people share a square.
            if self.image.as_deref().is_some_and(|image| {
                self.kind.starts_with("video.") || image.starts_with("/shots/")
            }) {
                "summary_large_image"
            } else {
                "summary"
            }
        );
        for (i, (language, path)) in self.alternates.iter().enumerate() {
            let href = esc(&public(path));
            if i == 0 {
                write!(
                    out,
                    r#"
  <link rel="alternate" hreflang="x-default" href="{href}">"#
                )
                .unwrap();
            }
            write!(
                out,
                r#"
  <link rel="alternate" hreflang="{}" href="{href}">"#,
                esc(language)
            )
            .unwrap();
        }
        if let Some(image) = &self.image {
            write!(
                out,
                r#"
  <meta property="og:image" content="{}">"#,
                esc(&public(image))
            )
            .unwrap();
        }
        if let Some(data) = &self.data {
            // Titles come from providers. Escaping <, > and & keeps any markup in
            // them from ending the block or changing how HTML parses it.
            write!(
                out,
                r#"
  <script type="application/ld+json">{}</script>"#,
                data.to_string()
                    .replace('<', "\\u003c")
                    .replace('>', "\\u003e")
                    .replace('&', "\\u0026")
            )
            .unwrap();
        }
        out
    }
}

/// A page that also describes itself for shared links.
pub fn page_with_card(
    title: &str,
    area: &str,
    query: &str,
    dock: &str,
    card: Option<&Card>,
    content: String,
) -> Html<String> {
    let mut nav = String::new();
    // Catalogue opens on click and offers its sections on hover or focus.
    write!(
        nav,
        r#"<div class="nav-menu"><a href="/catalog"{}>{}Catalogue{}</a><div class="menu split">"#,
        active(area == "catalog"),
        icon("catalog"),
        icon("down")
    )
    .unwrap();
    // Two columns: everything on screen, then music, which has its own genres.
    nav.push_str(r#"<div class="menu-col"><span class="menu-head">Everything</span>"#);
    for (key, name, glyph) in super::browse::GROUPS {
        if key == "music" {
            continue;
        }
        let href = if key.is_empty() {
            "/catalog".to_owned()
        } else {
            format!("/catalog?group={key}")
        };
        write!(nav, r#"<a href="{href}">{}{name}</a>"#, icon(glyph)).unwrap();
    }
    nav.push_str(r#"<span class="menu-rule" aria-hidden="true"></span>"#);
    for (href, name, glyph) in [
        ("/genres", "Genres", "tag"),
        ("/studios", "Studios", "studio"),
    ] {
        write!(nav, r#"<a href="{href}">{}{name}</a>"#, icon(glyph)).unwrap();
    }
    nav.push_str(r#"</div><div class="menu-col"><span class="menu-head">Music</span>"#);
    for (href, name, glyph) in [
        ("/catalog?group=music", "All music", "music"),
        ("/music/brainz?kind=release-group", "Releases", "album"),
        ("/music/genres", "Genres", "tag"),
        ("/music/connections", "Connections", "graph"),
    ] {
        write!(nav, r#"<a href="{href}">{}{name}</a>"#, icon(glyph)).unwrap();
    }
    nav.push_str("</div></div></div>");
    for (path, name, key, glyph) in [
        ("/providers", "Providers", "providers", "layers"),
        ("/status", "Status", "status", "pulse"),
    ] {
        write!(
            nav,
            r#"<a href="{path}"{}>{}{name}</a>"#,
            active(key == area),
            icon(glyph)
        )
        .unwrap();
    }
    write!(
        nav,
        r#"<a href="/docs" target="_blank" rel="noopener">API docs{}</a>"#,
        icon("launch")
    )
    .unwrap();
    let search = format!(
        r#"<form class="search" role="search" action="/catalog">
          <button aria-label="Search" title="Search">{}</button>
          <input type="search" name="q" value="{}" placeholder="Search catalogue…" aria-label="Search catalogue" maxlength="256" autocomplete="off">
          <kbd aria-hidden="true" class="js-only">/</kbd>
        </form>"#,
        icon("search"),
        esc(query)
    );
    let download = format!(
        r#"<a class="get" href="/download"{}>{}<span>Download</span></a>"#,
        active(area == "download"),
        icon("download")
    );
    Html(format!(
        include_str!("index.html"),
        lang = esc(card.and_then(|c| c.language.as_deref()).unwrap_or("en")),
        title = esc(title),
        head = card.map(Card::head).unwrap_or_default(),
        nav = nav,
        search = search,
        download = download,
        theme = icon("sun") + &icon("moon"),
        dock = dock,
        content = content,
        version = crate::VERSION,
        assets = assets(),
    ))
}

/// What the addresses of our own files end with, so that browsers read them
/// again after an update. In development every start counts as one.
pub fn assets() -> &'static str {
    static ASSETS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        if cfg!(debug_assertions) {
            let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
            format!("{}-{}", crate::VERSION, now.as_secs())
        } else {
            crate::VERSION.into()
        }
    });
    &ASSETS
}
/// A provider's logo on its brand colour, or its initials when no logo is bundled.
pub fn mark(provider: &str) -> String {
    const LOGOS: [&str; 13] = [
        "anilist",
        "apple",
        "deezer",
        "discogs",
        "imdb",
        "kitsu",
        "lastfm",
        "mal",
        "musicbrainz",
        "spotify",
        "tidal",
        "tmdb",
        "wikidata",
    ];
    let key = esc(provider);
    if LOGOS.contains(&provider) {
        return format!(
            r#"<span class="mark" data-provider="{key}"><svg aria-hidden="true"><use href="/providers.svg#{key}"/></svg></span>"#
        );
    }
    let initials = match provider {
        "anidb" => "aDB".to_owned(),
        "anime_lists" => "AL".to_owned(),
        "coverart" => "CA".to_owned(),
        "fanart" => "FA".to_owned(),
        "omdb" => "OM".to_owned(),
        "openopus" => "OO".to_owned(),
        "thexem" => "XEM".to_owned(),
        "tvdb" => "TV".to_owned(),
        "tvmaze" => "TVm".to_owned(),
        other => esc(&other.chars().take(2).collect::<String>().to_uppercase()),
    };
    format!(r#"<span class="mark" data-provider="{key}" aria-hidden="true">{initials}</span>"#)
}
/// What a provider contributes to the catalogue.
pub fn role(provider: &str) -> &'static str {
    match provider {
        "tmdb" => "Movies, TV and people",
        "tvdb" => "TV and anime",
        "tvmaze" => "TV schedules",
        "imdb" | "wikidata" => "Identifiers",
        "omdb" => "Ratings",
        "anidb" | "anilist" | "kitsu" | "mal" => "Anime",
        "anime_lists" => "Anime mappings",
        "thexem" => "Episode numbering",
        "musicbrainz" | "discogs" => "Music catalogue",
        "apple" | "deezer" | "spotify" | "tidal" => "Music store",
        "lastfm" => "Listening data",
        "coverart" => "Album covers",
        "fanart" => "Artwork",
        "openopus" => "Classical works",
        "audiodb" => "Pictures and texts",
        "genius" => "Stories of songs",
        "wikipedia" => "Articles",
        "setlistfm" | "ticketmaster" => "Concerts",
        "music_news" => "News",
        "wikidata_facts" => "Prizes and places",
        "book_catalog" => "Reviewed book editions",
        _ => "Source",
    }
}
pub fn provider(name: &str) -> &str {
    match name {
        "anidb" => "AniDB",
        "anilist" => "AniList",
        "audiodb" => "TheAudioDB",
        "genius" => "Genius",
        "wikipedia" => "Wikipedia",
        "setlistfm" => "setlist.fm",
        "ticketmaster" => "Ticketmaster",
        "music_news" => "Music news",
        "wikidata_facts" => "Wikidata's facts",
        "anime_lists" => "Anime Lists",
        "apple" | "apple_music" => "Apple Music",
        "listenbrainz" => "ListenBrainz",
        "trakt" => "Trakt",
        "coverart" => "Cover Art Archive",
        "deezer" => "Deezer",
        "discogs" => "Discogs",
        "fanart" => "Fanart",
        "kitsu" => "Kitsu",
        "lastfm" => "Last.fm",
        "mal" => "MyAnimeList",
        "musicbrainz" => "MusicBrainz",
        "omdb" => "OMDb",
        "openopus" => "Open Opus",
        "book_catalog" => "Local book catalog",
        "openlibrary" => "Open Library edition",
        "asin" => "ASIN",
        "isbn" => "ISBN",
        "spotify" => "Spotify",
        "thexem" => "TheXEM",
        "tidal" => "TIDAL",
        "tmdb" => "TMDB",
        "tvdb" => "TheTVDB",
        "tvmaze" => "TVmaze",
        "wikidata" => "Wikidata",
        "youtube" => "YouTube",
        "imdb" => "IMDb",
        "tmdb_order" => "TMDB order",
        _ => name,
    }
}
pub fn plural(n: impl std::fmt::Display, word: &str) -> String {
    format!("{n} {word}{}", if n.to_string() == "1" { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_data_cannot_carry_markup() {
        let card = Card {
            data: Some(serde_json::json!({"name": "<script>unsafe</script> & more"})),
            ..Card::plain("/catalog", "Catalogue", "")
        };
        let head = card.head();
        let data = head
            .split(r#"<script type="application/ld+json">"#)
            .nth(1)
            .unwrap();
        let data = data.strip_suffix("</script>").unwrap();
        assert!(!data.contains(['<', '>', '&']));
        let parsed: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(parsed["name"], "<script>unsafe</script> & more");
    }
}
