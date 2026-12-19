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
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if path.starts_with("https://") || path.starts_with("http://") {
        return path.to_owned();
    }
    let base = BASE.get_or_init(|| {
        std::env::var("HEYA_METADATA_PUBLIC_URL")
            .ok()
            .map(|url| url.trim_end_matches('/').to_owned())
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            .unwrap_or_else(|| "https://heya.media".into())
    });
    format!("{base}{path}")
}

/// How a page appears when its link is shared: its public address and the
/// preview card that chat apps and social sites draw from it.
pub struct Card {
    pub path: String,
    pub title: String,
    pub description: String,
    pub image: Option<String>,
    /// The Open Graph type, such as music.song or video.movie.
    pub kind: &'static str,
}

impl Card {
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
  <meta name="twitter:card" content="summary">"#,
            self.kind
        );
        if let Some(image) = &self.image {
            write!(
                out,
                r#"
  <meta property="og:image" content="{}">"#,
                esc(&public(image))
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
    let local = area != "public";

    let mut nav = String::new();
    if local {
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
            if href.starts_with("/music/brainz")
                && !(crate::musicbrainz::read_enabled() && crate::musicbrainz::clickhouse_enabled())
            {
                continue;
            }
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
    }
    write!(
        nav,
        r#"<a href="/docs" target="_blank" rel="noopener">API docs{}</a>"#,
        icon("launch")
    )
    .unwrap();
    let search = if local {
        format!(
            r#"<form class="search" role="search" action="/catalog">
          <button aria-label="Search" title="Search">{}</button>
          <input type="search" name="q" value="{}" placeholder="Search catalogue…" aria-label="Search catalogue" maxlength="256" autocomplete="off">
          <kbd aria-hidden="true" class="js-only">/</kbd>
        </form>"#,
            icon("search"),
            esc(query)
        )
    } else {
        String::new()
    };
    let download = if local {
        format!(
            r#"<a class="get" href="/download"{}>{}<span>Download</span></a>"#,
            active(area == "download"),
            icon("download")
        )
    } else {
        String::new()
    };
    Html(format!(
        include_str!("index.html"),
        title = esc(title),
        head = card.map(Card::head).unwrap_or_default(),
        nav = nav,
        search = search,
        download = download,
        theme = icon("sun") + &icon("moon"),
        dock = dock,
        content = content,
        version = crate::VERSION
    ))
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
        "acoustid" => "AC".to_owned(),
        "anidb" => "aDB".to_owned(),
        "anime_lists" => "AL".to_owned(),
        "coverart" => "CA".to_owned(),
        "fanart" => "FA".to_owned(),
        "lrclib" => "LR".to_owned(),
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
        "acoustid" => "Audio fingerprints",
        "coverart" => "Album covers",
        "fanart" => "Artwork",
        "lrclib" => "Lyrics",
        "openopus" => "Classical works",
        _ => "Source",
    }
}
pub fn provider(name: &str) -> &str {
    match name {
        "acoustid" => "AcoustID",
        "anidb" => "AniDB",
        "anilist" => "AniList",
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
        "lrclib" => "LRCLIB",
        "mal" => "MyAnimeList",
        "musicbrainz" => "MusicBrainz",
        "omdb" => "OMDb",
        "openopus" => "Open Opus",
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
