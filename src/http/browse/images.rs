//! Display URLs only. Provider references in the database, API and viewer
//! always retain their original resolution.
use super::Image;
use reqwest::Url;

pub(super) fn tmdb(path: &str, width: &str) -> Option<String> {
    (path.starts_with('/')
        && !path.contains("..")
        && path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'/' | b'_')))
    .then(|| {
        // TMDB only serves SVG at original resolution. Request its PNG
        // rendition for resized logos without changing the saved path.
        if width != "original"
            && let Some(stem) = path.strip_suffix(".svg")
        {
            return format!("https://image.tmdb.org/t/p/{width}{stem}.png");
        }
        format!("https://image.tmdb.org/t/p/{width}{path}")
    })
    .map(|url| {
        if width == "original" {
            url
        } else {
            super::cache::display(url)
        }
    })
}

pub(super) fn external(path: &str) -> Option<Url> {
    let url = Url::parse(path).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    match url.host_str()? {
        h if h.ends_with(".mzstatic.com") => Some(url),
        "coverartarchive.org"
        | "artworks.thetvdb.com"
        | "static.tvmaze.com"
        | "s4.anilist.co"
        | "media.kitsu.app"
        | "i.discogs.com"
        | "cdn-images.dzcdn.net"
        | "e-cdns-images.dzcdn.net"
        | "resources.tidal.com"
        | "assets.fanart.tv"
        | "r2.theaudiodb.com" => Some(url),
        "raw.githubusercontent.com" if logo_card(url.path()) => Some(url),
        _ => None,
    }
}

/// Studio and network cards come from exactly two community folders: one
/// file directly inside each, with no encoded separators or dot segments.
fn logo_card(path: &str) -> bool {
    let name = path
        .strip_prefix("/Entree3k/Jellyfin/main/studios/")
        .and_then(|rest| rest.strip_suffix("/thumb.webp"))
        .or_else(|| path.strip_prefix("/Kometa-Team/Default-Images/master/studio/"));
    name.is_some_and(|name| {
        let lower = name.to_ascii_lowercase();
        !name.is_empty()
            && !name.contains(['/', '\\'])
            && !name.contains("..")
            && !["%2f", "%5c", "%2e"].iter().any(|bad| lower.contains(bad))
    })
}

pub(super) fn original(img: &Image) -> Option<String> {
    if img.source == "tmdb" {
        tmdb(&img.path, "original")
    } else {
        external(&img.path).map(Into::into)
    }
}

pub(super) fn thumbnail(img: &Image) -> Option<String> {
    if img.source == "tmdb" {
        let size = match img.category.as_str() {
            "profile" => "w185",
            "backdrop" | "still" | "logo" => "w300",
            _ => "w342",
        };
        return tmdb(&img.path, size);
    }
    // AniList calls its 100-pixel file "medium". The cached poster
    // must be made from the larger file, including for mapped seasons.
    if img.source == "anilist" {
        return preview(&img.path);
    }
    if let Some(thumb) = img.thumbnail.as_deref().and_then(external) {
        return Some(super::cache::display(thumb.into()));
    }
    preview(&img.path)
}

pub(super) fn preview(path: &str) -> Option<String> {
    provider_preview(path).map(super::cache::display)
}

fn provider_preview(path: &str) -> Option<String> {
    let mut url = external(path)?;
    // Signed URLs must be used verbatim. Transform only known image paths
    // on the corresponding provider's CDN, never arbitrary URL substrings.
    if url.query().is_some() || url.fragment().is_some() {
        return Some(url.into());
    }
    let path = url.path();
    let (parent, file) = path.rsplit_once('/')?;
    let sized = match url.host_str()? {
        "assets.fanart.tv" if path.starts_with("/fanart/") => {
            Some(path.replacen("/fanart/", "/bigpreview/", 1))
        }
        "r2.theaudiodb.com" if path.starts_with("/images/media/") => Some(format!("{path}/small")),
        "artworks.thetvdb.com" if path.starts_with("/banners/") => file
            .rsplit_once('.')
            .filter(|(stem, ext)| !stem.ends_with("_t") && matches!(*ext, "jpg" | "png" | "jpeg"))
            .map(|(stem, ext)| format!("{parent}/{stem}_t.{ext}")),
        "coverartarchive.org" => file
            .strip_suffix(".jpg")
            .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            .map(|id| format!("{parent}/{id}-250.jpg")),
        h if h.ends_with(".mzstatic.com")
            && path.starts_with("/image/")
            && file == "600x600bb.jpg" =>
        {
            Some(format!("{parent}/300x300bb.jpg"))
        }
        "cdn-images.dzcdn.net" | "e-cdns-images.dzcdn.net" if path.starts_with("/images/") => file
            .split_once('-')
            .filter(|(size, _)| matches!(*size, "500x500" | "1000x1000"))
            .map(|(_, tail)| format!("{parent}/250x250-{tail}")),
        "resources.tidal.com"
            if path.starts_with("/images/")
                && matches!(file, "750x750.jpg" | "640x640.jpg" | "1280x1280.jpg") =>
        {
            Some(format!("{parent}/320x320.jpg"))
        }
        _ => None,
    };
    if let Some(path) = sized {
        url.set_path(&path);
    }
    Some(url.into())
}

pub(super) fn backdrop(art: &[Image]) -> Option<String> {
    art.iter()
        .filter(|a| {
            matches!(
                a.category.as_str(),
                "backdrop"
                    | "artistbackground"
                    | "artist4kbackground"
                    | "moviebackground"
                    | "movie4kbackground"
                    | "showbackground"
                    | "show4kbackground"
            ) && a.language.is_none()
        })
        .filter_map(|a| {
            // Fanart's largest preview is only 400 px. Prefer a screen-sized
            // TMDB backdrop whenever available, even on a highly rated title.
            let url = if a.source == "tmdb" {
                tmdb(&a.path, "w1280")
            } else {
                thumbnail(a)
            }?;
            Some((a, url))
        })
        .max_by_key(|(a, _)| {
            (
                a.source == "tmdb",
                a.likes.unwrap_or(0),
                a.width,
                std::cmp::Reverse(&a.id),
            )
        })
        .map(|(_, url)| url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::screen::image;
    use serde_json::json;

    #[test]
    fn logo_cards_only_come_from_the_two_logo_folders() {
        for ok in [
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/%230/thumb.webp",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio/20th%20Century%20Studios.jpg",
        ] {
            assert!(external(ok).is_some(), "{ok}");
        }
        for bad in [
            // Other files, folders and repositories on the same host.
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/README.md",
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/HBO/poster.webp",
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/thumb.webp",
            "https://raw.githubusercontent.com/Entree3k/Other/main/studios/HBO/thumb.webp",
            "https://raw.githubusercontent.com/someone/Jellyfin/main/studios/HBO/thumb.webp",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio/",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio/a/b.jpg",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/network/x.jpg",
            // Traversal, literal or encoded.
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/../../../../x/y/main/a/thumb.webp",
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/%2e%2e/thumb.webp",
            "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/a%2F..%2F..%2Fb/thumb.webp",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio/..%2f..%2fsecret.jpg",
            "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio/a%5Cb.jpg",
            // Other hosts, schemes, ports and credentials.
            "https://raw.githubusercontent.com.example.test/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "https://githubusercontent.com/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "https://github.com/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "http://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "https://raw.githubusercontent.com:8443/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
            "https://user@raw.githubusercontent.com/Entree3k/Jellyfin/main/studios/HBO/thumb.webp",
        ] {
            assert!(external(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn previews_are_scoped_to_the_provider_and_idempotent() {
        for (root, original, small) in [
            (
                "assets.fanart.tv",
                "fanart/poster.jpg",
                "bigpreview/poster.jpg",
            ),
            (
                "artworks.thetvdb.com",
                "banners/season/10.png",
                "banners/season/10_t.png",
            ),
            (
                "coverartarchive.org",
                "release/id/42.jpg",
                "release/id/42-250.jpg",
            ),
            (
                "is1-ssl.mzstatic.com",
                "image/thumb/ab/600x600bb.jpg",
                "image/thumb/ab/300x300bb.jpg",
            ),
            (
                "cdn-images.dzcdn.net",
                "images/artist/hash/1000x1000-80.jpg",
                "images/artist/hash/250x250-80.jpg",
            ),
            (
                "resources.tidal.com",
                "images/id/750x750.jpg",
                "images/id/320x320.jpg",
            ),
        ] {
            let path = format!("https://{root}/{original}");
            let expected = format!("https://{root}/{small}");
            assert_eq!(preview(&path).unwrap(), expected);
            assert_eq!(preview(&expected).unwrap(), expected);
        }
        let signed = "https://assets.fanart.tv/fanart/cover.jpg?signature=test";
        assert_eq!(preview(signed).as_deref(), Some(signed));
        assert!(preview("https://assets.fanart.tv.example.org/fanart/cover.jpg").is_none());
        assert!(preview("http://assets.fanart.tv/fanart/cover.jpg").is_none());
    }

    #[test]
    fn embedded_previews_leave_the_image_and_links_intact() {
        let path = "https://i.discogs.com/large/signed.jpg";
        let small = "https://i.discogs.com/small/other.jpg";
        let mut img = image("discogs", "profile", path.into(), &json!({"uri150":small}));
        assert_eq!(thumbnail(&img).as_deref(), Some(small));
        assert_eq!(original(&img).as_deref(), Some(path));
        img.thumbnail = Some("https://example.test/other.jpg".into());
        assert_eq!(thumbnail(&img).as_deref(), Some(path));
        assert_eq!(img.path, path);
    }

    #[test]
    fn use_screen_sized_heroes_and_small_gallery_images() {
        let logo = image("tmdb", "logo", "/logo.svg".into(), &json!({}));
        assert!(thumbnail(&logo).unwrap().ends_with("/w300/logo.png"));
        assert!(original(&logo).unwrap().ends_with("/original/logo.svg"));
        let tmdb = image("tmdb", "backdrop", "/scene.jpg".into(), &json!({}));
        let fanart = image(
            "fanart",
            "movie4kbackground",
            "https://assets.fanart.tv/fanart/4k.jpg".into(),
            &json!({"likes":"200"}),
        );
        assert!(thumbnail(&tmdb).unwrap().ends_with("/w300/scene.jpg"));
        assert!(original(&tmdb).unwrap().ends_with("/original/scene.jpg"));
        assert!(
            backdrop(std::slice::from_ref(&fanart))
                .unwrap()
                .ends_with("/bigpreview/4k.jpg")
        );
        assert!(
            backdrop(&[fanart, tmdb])
                .unwrap()
                .ends_with("/w1280/scene.jpg")
        );
    }
}
