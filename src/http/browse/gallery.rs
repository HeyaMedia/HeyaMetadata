use super::*;
use std::{cmp::Reverse, collections::BTreeMap};

fn logo(a: &Image) -> bool {
    matches!(
        a.category.as_str(),
        "logo"
            | "clearlogo"
            | "hdmovielogo"
            | "movielogo"
            | "hdtvlogo"
            | "tvlogo"
            | "musiclogo"
            | "hdmusiclogo"
    ) || a.path.contains("/clearlogo/")
        || a.path.contains("/clearlogos/")
}

/// Keep the actual heading available even with blocked images or no script.
pub(super) fn heading(
    title: &str,
    kind: &str,
    language: &str,
    art: &[Image],
    lazy: bool,
) -> String {
    let title = esc(title);
    if !matches!(kind, "movie" | "tv" | "anime" | "artist") {
        return title;
    }
    let requested = language.split('-').next().unwrap_or("en");
    let mut choices = art
        .iter()
        .filter(|a| logo(a))
        .filter_map(|a| {
            let label = a.language.as_deref().unwrap_or("und");
            let lang = match label.split('-').next()? {
                lang if lang.eq_ignore_ascii_case(requested) && requested != "und" => 0,
                "" | "und" | "00" | "xx" if matches!(requested, "en" | "und") => 1,
                "en" if requested == "und" => 2,
                _ => return None,
            };
            let quality = match a.category.as_str() {
                "hdmovielogo" | "hdtvlogo" | "hdmusiclogo" => 0,
                "logo" => 1,
                _ => 2,
            };
            let url = if a.source == "tmdb" {
                tmdb(&a.path, "w500")?
            } else {
                thumbnail(a)?
            };
            Some((
                (
                    lang,
                    Reverse(a.likes.unwrap_or(0)),
                    quality,
                    Reverse(a.width),
                ),
                url,
                &a.source,
            ))
        })
        .collect::<Vec<_>>();
    choices.sort_by_key(|(rank, _, _)| *rank);
    let Some((_, url, source)) = choices.first() else {
        return title;
    };
    let alternate = choices
        .iter()
        .skip(1)
        .filter(|(_, path, _)| path != url)
        .min_by_key(|(_, _, provider)| provider == source)
        .map(|(_, path, _)| format!(r#" data-alternate="{}""#, esc(path)))
        .unwrap_or_default();
    let loading = if lazy { "lazy" } else { "eager" };
    format!(
        r#"<img class="title-logo" alt="" loading="{loading}" src="{}"{alternate}><span>{title}</span>"#,
        esc(url)
    )
}

fn category(a: &Image) -> (&'static str, &'static str) {
    let path = &a.path;
    match a.category.as_str() {
        _ if logo(a) => ("Logos", "wide"),
        "movieart" | "hdmovieclearart" | "clearart" | "hdclearart" => ("Clear art", "wide"),
        "characterart" => ("Characters", "tall"),
        "moviebanner" | "seasonbanner" | "tvbanner" | "musicbanner" => ("Banners", "banner"),
        "moviedisc" | "cdart" => ("Disc art", "square"),
        "profile" | "artistthumb" => ("Portraits", "square"),
        "movieposter" | "tvposter" | "poster" | "entry_poster" => ("Posters", "tall"),
        "seasonposter" => ("Season posters", "tall"),
        "moviethumb" | "tvthumb" | "seasonthumb" => ("Thumbnails", "wide"),
        "moviesquare" | "tvsquare" => ("Square art", "square"),
        "still" => ("Stills", "wide"),
        "cover" | "front" | "back" | "albumcover" => ("Covers", "square"),
        "backdrop" | "showbackground" | "moviebackground" | "movie4kbackground"
        | "artistbackground" | "artist4kbackground" => ("Backdrops", "wide"),
        _ if path.contains("/seasonswide/")
            || path.contains("/banners/graphical/")
            || path.contains("/banners/blank/")
            || path.matches("/banners/").count() > 1 =>
        {
            ("Banners", "banner")
        }
        _ if path.contains("/seasons/")
            || (path.contains("/season/") && path.contains("/posters/")) =>
        {
            ("Season posters", "tall")
        }
        _ if path.contains("/posters/") => ("Posters", "tall"),
        _ if path.contains("/backgrounds/") || path.contains("/fanart/") => ("Backdrops", "wide"),
        _ => ("Other artwork", "square"),
    }
}

// A cast member may have many roles. Take one portrait per verified
// person in credit order, directly from the saved credits. No person
// request is needed to open the gallery.
pub(super) async fn portraits(
    pool: &PgPool,
    id: Uuid,
    language: &str,
) -> Result<Vec<(Image, String)>, ApiError> {
    let mut snapshot = crate::archive::catalog::scope(pool, &[id])
        .await
        .map_err(ApiError::unavailable)?;
    let rows: Vec<(String,String)> = sqlx::query_as(
        "SELECT photo,name FROM (
            SELECT DISTINCT ON (l->>'entity_id') l->>'image' AS photo,l->>'title' AS name,n
            FROM projection p CROSS JOIN LATERAL jsonb_array_elements(p.links) WITH ORDINALITY AS credit(l,n)
            JOIN claim c ON c.entity_id=(l->>'entity_id')::uuid AND c.kind='person'
                AND c.scheme='tmdb' AND c.value=l#>>'{target,value}'
            JOIN entity e ON e.id=c.entity_id AND NOT e.retired
            WHERE p.entity_id=$1 AND p.language=$2 AND l->>'source'='tmdb'
                AND l->>'relation' IN ('cast','guest_stars') AND l->>'image' IS NOT NULL
                AND l#>>'{target,scheme}'='tmdb' AND l#>>'{target,kind}'='person'
            ORDER BY l->>'entity_id',n
        ) people ORDER BY n")
        .bind(id).bind(language).fetch_all(&mut *snapshot).await.map_err(ApiError::unavailable)?;
    Ok(rows
        .into_iter()
        .filter(|(path, _)| tmdb(path, "w185").is_some())
        .map(|(path, name)| {
            (
                catalog::screen::image("tmdb", "profile", path, &serde_json::Value::Null),
                name,
            )
        })
        .collect())
}

/// Returns the artwork type shortcuts and the gallery.
pub(super) fn render(art: &[Image], portraits: &[(Image, String)]) -> (String, String) {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut providers = BTreeMap::new();
    for a in art {
        let Some(src) = thumbnail(a) else {
            continue;
        };
        groups.entry(category(a)).or_default().push((a, src, None));
        *providers.entry(&a.source).or_insert(0usize) += 1;
    }
    for (a, name) in portraits {
        if let Some(src) = tmdb(&a.path, "w185") {
            groups
                .entry(("Cast portraits", "tall"))
                .or_default()
                .push((a, src, Some(name)));
            *providers.entry(&a.source).or_insert(0usize) += 1;
        }
    }
    let count: usize = providers.values().sum();
    let mut out = format!(
        r#"<div class="art-head"><h2>Artwork <small>{count}</small></h2><label class="js-only">Source <select id="art-source"><option value="">All providers</option>"#
    );
    for (provider, n) in providers {
        write!(
            out,
            r#"<option value="{}">{} ({n})</option>"#,
            esc(provider),
            esc(ui::provider(provider))
        )
        .unwrap();
    }
    out.push_str("</select></label></div>");
    // The type shortcuts ride in the record bar under the masthead.
    let mut jump =
        String::from(r#"<nav class="dock-jump" aria-label="Artwork types"><div class="tabs">"#);
    for (i, ((name, _), items)) in groups.iter().enumerate() {
        write!(
            jump,
            r##"<a href="#art-{i}">{name} <small>{}</small></a>"##,
            items.len()
        )
        .unwrap();
    }
    jump.push_str("</div></nav>");
    for (i, ((name, shape), mut items)) in groups.into_iter().enumerate() {
        // A gallery can combine several provider categories (e.g. HD
        // and standard logos). Keep credit order for unscored portraits.
        items.sort_by_key(|(a, _, _)| Reverse(a.likes));
        write!(out,r#"<section class="art-group" id="art-{i}"><h3>{name} <small>{}</small></h3><div class="gallery {shape}">"#,items.len()).unwrap();
        for (a, thumb, subject) in items {
            let full = original(a).unwrap_or_else(|| thumb.clone());
            let mut meta = vec![];
            if let Some(likes) = a.likes {
                meta.push(if likes == 1 {
                    "1 like".to_owned()
                } else {
                    format!("{likes} likes")
                });
            }
            if subject.is_some() {
                meta.push(esc(ui::provider(&a.source)));
            }
            if let Some((w, h)) = a.width.zip(a.height) {
                meta.push(format!("{w} × {h}"))
            }
            if let Some(lang) = a.language.as_deref().filter(|l| !l.is_empty()) {
                meta.push(esc(&lang.to_uppercase()))
            }
            if meta.is_empty() {
                meta.push(esc(&a.category.replace('_', " ")))
            }
            let provider = subject
                .map(|name| esc(name))
                .unwrap_or_else(|| esc(ui::provider(&a.source)));
            write!(out,r#"<a data-source="{}" href="{}" target="_blank" rel="noopener"><img src="{}" loading="lazy" decoding="async" alt="{name} · {provider}"><b>{provider}</b><small>{}</small></a>"#,esc(&a.source),esc(&full),esc(&thumb),meta.join(" · ")).unwrap();
        }
        out.push_str("</div></section>");
    }
    write!(out,r#"<dialog class="viewer" aria-label="Artwork viewer"><div><button aria-label="Previous image">{}</button><p aria-live="polite"></p><button aria-label="Next image">{}</button><a href="/" target="_blank" rel="noopener" aria-label="Open original">{}</a><button aria-label="Close">{}</button></div><img alt=""></dialog>"#,icon("left"),icon("right"),icon("launch"),icon("close")).unwrap();
    (jump, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fanart_votes_are_numeric_across_logo_types_and_in_art_selections() {
        let art = |kind, file: &str, likes: &str| {
            let mut a = catalog::screen::image(
                "fanart",
                kind,
                format!("https://assets.fanart.tv/{file}"),
                &serde_json::json!({"likes":likes}),
            );
            if kind.ends_with("logo") {
                a.language = Some("en".to_owned());
            }
            a
        };
        let images = [
            art("hdmovielogo", "low.png", "2"),
            art("movielogo", "high.png", "12"),
            art("movieposter", "poster-a.jpg", "1"),
            art("movieposter", "poster-b.jpg", "10"),
            art("moviebackground", "bg-a.jpg", "3"),
            art("movie4kbackground", "bg-b.jpg", "23"),
        ];
        let (_, html) = render(&images, &[]);
        assert!(html.find("high.png").unwrap() < html.find("low.png").unwrap());
        assert!(html.contains("<small>1 like</small>") && html.contains("<small>12 likes · EN"));
        assert!(
            heading("Movie", "movie", "en-US", &images, false)
                .contains(r#"src="https://assets.fanart.tv/high.png""#)
        );
        assert!(cover(&images).unwrap().ends_with("poster-b.jpg"));
        assert!(backdrop(&images).unwrap().ends_with("bg-b.jpg"));
    }

    #[test]
    fn hero_prefers_matching_language_then_hd_and_an_independent_backup() {
        let art = |source, kind, path: &str, lang: &str| {
            catalog::screen::image(
                source,
                kind,
                path.into(),
                &serde_json::json!({"iso_639_1":lang}),
            )
        };
        let art = [
            art(
                "fanart",
                "movielogo",
                "https://assets.fanart.tv/sd.png",
                "en",
            ),
            art(
                "fanart",
                "hdmovielogo",
                "https://assets.fanart.tv/hd.png",
                "en",
            ),
            art("tmdb", "logo", "/local.svg", "da"),
            art("tmdb", "logo", "/other.png", "en"),
        ];
        let html = heading("A & B", "movie", "en-US", &art, true);
        assert!(html.contains(r#"loading="lazy" src="https://assets.fanart.tv/hd.png""#));
        assert!(html.contains(r#"data-alternate="https://image.tmdb.org/t/p/w500/other.png""#));
        assert!(html.ends_with("<span>A &amp; B</span>"));
        let danish = heading("Titel", "movie", "da-DK", &art, false);
        assert!(danish.contains(r#"src="https://image.tmdb.org/t/p/w500/local.png""#));
        assert_eq!(
            heading("千と千尋の神隠し", "movie", "ja-JP", &art, false),
            "千と千尋の神隠し"
        );
    }

    #[test]
    fn hero_keeps_text_when_no_safe_logo_belongs_on_the_record() {
        let art = |source, kind, path: &str| {
            catalog::screen::image(source, kind, path.into(), &serde_json::Value::Null)
        };
        let clear = art(
            "tvdb",
            "artwork",
            "https://artworks.thetvdb.com/banners/clearlogo/series.png",
        );
        for kind in ["tv", "anime"] {
            assert!(
                heading("Show", kind, "en-US", std::slice::from_ref(&clear), false)
                    .contains("series_t.png")
            );
        }
        for kind in [
            "season",
            "episode",
            "release",
            "recording",
            "person",
            "collection",
        ] {
            assert_eq!(
                heading("<Name>", kind, "und", std::slice::from_ref(&clear), false),
                "&lt;Name&gt;"
            );
        }
        let rejected = [
            art("tmdb", "poster", "/poster.jpg"),
            art("tmdb", "logo", "/../unsafe.png"),
            art(
                "fanart",
                "musiclogo",
                "https://assets.fanart.tv.example.org/logo.png",
            ),
            art("fanart", "clearart", "https://assets.fanart.tv/art.png"),
        ];
        assert_eq!(
            heading("Artist", "artist", "und", &rejected, false),
            "Artist"
        );
    }

    #[test]
    fn logos_after_two_dozen_posters_are_labelled_and_filterable() {
        let art = |source, kind, path| {
            catalog::screen::image(source, kind, path, &serde_json::Value::Null)
        };
        let mut images: Vec<_> = (0..35)
            .map(|id| art("tmdb", "poster", format!("/{id}.jpg")))
            .collect();
        images.push(art(
            "fanart",
            "hdmovielogo",
            "https://assets.fanart.tv/logo.png".into(),
        ));
        images.push(art(
            "tvdb",
            "artwork",
            "https://artworks.thetvdb.com/banners/graphical/image.jpg".into(),
        ));
        images.push(art(
            "apple",
            "cover",
            "https://mzstatic.com.example.org/fake.jpg".into(),
        ));
        let (_, html) = render(&images, &[]);
        assert_eq!(html.matches("data-source=").count(), 37);
        assert!(html.contains("Logos") && html.contains("Fanart (1)") && html.contains("Banners"));
        assert!(!html.contains("example.org") && !html.contains("paging"));
    }
}
