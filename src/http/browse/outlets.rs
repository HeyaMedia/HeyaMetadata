//! Where to listen or watch. Heroes link straight to the services that carry
//! a title, so a shared page leads to the media itself.
use super::*;
use reqwest::Url;

/// Services that carry the media itself, by the name `sites` gives them.
const SERVICES: &[&str] = &[
    "Spotify",
    "Apple Music",
    "YouTube Music",
    "YouTube",
    "Deezer",
    "TIDAL",
    "Amazon",
    "Qobuz",
    "SoundCloud",
    "Bandcamp",
    "Audiomack",
    "Napster",
    "Beatport",
    "Mixcloud",
    "Niconico",
    "mora",
    "OTOTOY",
    "Melon",
];

pub(super) fn web(url: &str) -> Option<Url> {
    Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "https" | "http"))
}

/// Each music service's page for a record, from the IDs the record carries.
pub(super) fn from_ids<'a>(
    kind: &str,
    ids: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Vec<Url> {
    let (page, song) = match kind {
        "artist" => ("artist", "artist"),
        "release" | "release_group" => ("album", "album"),
        "recording" => ("track", "song"),
        _ => return Vec::new(),
    };
    ids.into_iter()
        .filter_map(|(scheme, id)| {
            let url = match scheme.as_str() {
                "spotify" if catalog::optional::spotify_id(id) => {
                    format!("https://open.spotify.com/{page}/{id}")
                }
                "deezer" if catalog::lookup::positive(id) => {
                    format!("https://www.deezer.com/{page}/{id}")
                }
                "apple" if catalog::lookup::positive(id) => {
                    format!("https://music.apple.com/{song}/{id}")
                }
                "tidal" if catalog::lookup::positive(id) => {
                    format!("https://tidal.com/browse/{page}/{id}")
                }
                _ => return None,
            };
            web(&url)
        })
        .collect()
}

/// An album's pages on music services. Its editions from other providers
/// are grouped in the artist's discography; each carries that provider's ID.
pub(super) async fn editions(
    pool: &PgPool,
    nodes: &[data::Node],
    id: Uuid,
) -> Result<Vec<Url>, ApiError> {
    let Some(artist) = tracks::artist(nodes, None) else {
        return Ok(Vec::new());
    };
    let Some(discography) = catalog::discography::read(pool, artist)
        .await
        .map_err(ApiError::unavailable)?
    else {
        return Ok(Vec::new());
    };
    let Some(item) = discography
        .items
        .iter()
        .find(|item| item.versions.iter().any(|l| l.entity_id == Some(id)))
    else {
        return Ok(Vec::new());
    };
    let ids: Vec<(String, String)> = item
        .versions
        .iter()
        .filter_map(|l| l.target.as_ref())
        .map(|t| (t.scheme.clone(), t.value.clone()))
        .collect();
    Ok(from_ids("release", ids.iter().map(|(a, b)| (a, b))))
}

/// One link per service, services only, the best known first, at most eight.
pub(super) fn services(urls: impl IntoIterator<Item = Url>) -> Vec<Url> {
    let mut out: Vec<(usize, Url)> = Vec::new();
    for url in urls {
        if let (_, Some(name)) = sites::mark(&url)
            && let Some(rank) = SERVICES.iter().position(|s| *s == name)
            && !out.iter().any(|(seen, _)| *seen == rank)
        {
            out.push((rank, url));
        }
    }
    out.sort_by_key(|(rank, _)| *rank);
    out.into_iter().take(8).map(|(_, url)| url).collect()
}

/// The hero's row of service marks, such as "Listen on" and the marks.
pub(super) fn row(label: &str, urls: &[Url]) -> String {
    if urls.is_empty() {
        return String::new();
    }
    let mut out = format!(r#"<div class="elsewhere"><span>{label}</span><span class="tiles">"#);
    for url in urls {
        let (mut mark, name) = sites::mark(url);
        let name = name.unwrap_or_else(|| url.host_str().unwrap_or_default());
        // A service without a bundled logo shows its initials, not a bare arrow.
        if !mark.contains("data-site") {
            let initials: String = name
                .split_whitespace()
                .filter_map(|w| w.chars().next())
                .chain(name.chars().skip(1).take(1))
                .take(2)
                .collect();
            mark = format!(r#"<span class="site initials">{}</span>"#, esc(&initials));
        }
        write!(
            out,
            r#"<a href="{}" target="_blank" rel="noopener noreferrer" title="{1}" aria-label="{1}">{mark}</a>"#,
            esc(url.as_str()),
            esc(name)
        )
        .unwrap();
    }
    out + "</span></div>"
}

/// The rows above in one panel, which the hero pins along its right edge.
pub(super) fn dock(label: &str, rows: &str) -> String {
    if rows.is_empty() {
        return String::new();
    }
    format!(r#"<aside class="outlets" aria-label="{label}">{rows}</aside>"#)
}

/// The viewer's country for regional availability, from their language
/// preferences, such as DK from en-DK. Someone reading English in Denmark
/// often lists en-GB first and then several -DK tags, so the country named
/// most often wins, then the earliest. Without one, the US.
pub(super) fn region(headers: &axum::http::HeaderMap) -> String {
    let named: Vec<String> = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .into_iter()
        .flat_map(|v| v.split(','))
        .filter_map(|tag| {
            let tag = tag.split(';').next()?.trim();
            tag.split('-')
                .skip(1)
                .find(|r| r.len() == 2 && r.bytes().all(|b| b.is_ascii_alphabetic()))
                .map(str::to_ascii_uppercase)
        })
        .collect();
    let count = |r: &String| named.iter().filter(|n| *n == r).count();
    named
        .iter()
        .enumerate()
        .max_by_key(|(i, r)| (count(r), std::cmp::Reverse(*i)))
        .map_or_else(|| "US".to_owned(), |(_, r)| r.clone())
}

/// The viewer's country as Cloudflare names it, or from the language. Only for
/// a page that no proxy keeps.
pub(super) fn country(headers: &axum::http::HeaderMap) -> String {
    let named = headers.get("cf-ipcountry").and_then(|v| v.to_str().ok());
    // XX is an address without a country, and Tor has a number in its code.
    chosen(named)
        .filter(|code| code != "XX")
        .unwrap_or_else(|| region(headers))
}

/// A country the viewer picked, when it is a valid two-letter code.
pub(super) fn chosen(region: Option<&str>) -> Option<String> {
    region
        .filter(|r| r.len() == 2 && r.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
}

/// Keep the market in each provider's tooltip and accessible name.
pub(super) fn offers(offers: &[availability::Offer], region: &str) -> String {
    let rank = |kind: &str| match kind {
        "stream" => 0,
        "free" => 1,
        "ads" => 2,
        "rent" => 3,
        "buy" => 4,
        _ => 5,
    };
    let mut list: Vec<&availability::Offer> = offers.iter().collect();
    list.sort_by_key(|o| rank(o.kind));
    let mut seen: Vec<&str> = Vec::new();
    list.retain(|o| {
        let new = !seen.contains(&o.name.as_str());
        seen.push(&o.name);
        new
    });
    if list.is_empty() {
        return String::new();
    }
    let region = esc(region);
    let mut out =
        String::from(r#"<div class="elsewhere watch"><span>Watch on</span><span class="tiles">"#);
    for offer in list.iter().take(9) {
        let how = match offer.kind {
            "stream" => "Stream",
            "free" => "Free",
            "ads" => "Free with ads",
            "rent" => "Rent",
            "buy" => "Buy",
            _ => "Watch",
        };
        let face = match &offer.logo {
            Some(url) => format!(r#"<img src="{}" alt="" loading="lazy">"#, esc(url)),
            None => format!(
                "<b>{}</b>",
                esc(&offer.name.chars().take(2).collect::<String>())
            ),
        };
        write!(
            out,
            r#"<a class="offer" href="{}" target="_blank" rel="noopener noreferrer" title="{1} · {how} · {region}" aria-label="{1}, {how}, {region}">{face}</a>"#,
            esc(&offer.url),
            esc(&offer.name)
        )
        .unwrap();
    }
    out + "</span></div>"
}

/// Opens the title's trailer in the video player, or on YouTube without scripts.
pub(super) fn trailer(video: &str, title: &str) -> String {
    format!(
        r#"<a class="ghost hero-trailer" href="https://www.youtube.com/watch?v={0}" target="_blank" rel="noopener noreferrer" data-video-id="{0}" data-video-title="{1}">{2}<span>Trailer</span></a>"#,
        esc(video),
        esc(title),
        icon("play")
    )
}

/// Copies the page's public link, or opens the system share sheet on phones.
pub(super) fn share(card: &ui::Card) -> String {
    format!(
        r#"<button type="button" class="ghost hero-share js-only" data-share="{}" data-share-title="{}" aria-label="Share" title="Share">{}<span class="label">Share</span></button>"#,
        esc(&card.url()),
        esc(&card.title),
        icon("share")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_comes_from_the_first_tag_with_a_country() {
        let mut headers = axum::http::HeaderMap::new();
        assert_eq!(region(&headers), "US");
        for (named, country) in [("DK", "DK"), ("XX", "US"), ("T1", "US")] {
            headers.insert("cf-ipcountry", named.parse().unwrap());
            assert_eq!(super::country(&headers), country);
        }
        headers.insert(
            "accept-language",
            "da, en-gb;q=0.8, en;q=0.7".parse().unwrap(),
        );
        assert_eq!(region(&headers), "GB");
        headers.insert("accept-language", "en-DK,en;q=0.9".parse().unwrap());
        assert_eq!(region(&headers), "DK");
        headers.insert("accept-language", "zh-Hant-TW".parse().unwrap());
        assert_eq!(region(&headers), "TW");
        headers.insert("accept-language", "fr".parse().unwrap());
        assert_eq!(region(&headers), "US");
        headers.insert(
            "accept-language",
            "en-GB,en-DK,da-DK,ja-DK".parse().unwrap(),
        );
        assert_eq!(region(&headers), "DK");
        assert_eq!(chosen(Some("se")).as_deref(), Some("SE"));
        assert_eq!(chosen(Some("S3")), None);
    }
}
