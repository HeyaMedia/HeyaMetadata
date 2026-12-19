//! JustWatch availability from TMDb. Normalize once across all regions.
//! No tracking links, storefront guesses, or country inference from language.
use super::{
    lookup::positive,
    model::*,
    screen::{list, text},
};
use crate::movies::SourceKey;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const KINDS: [&str; 5] = ["stream", "free", "ads", "rent", "buy"];

pub fn key(kind: &str, ids: &Claims) -> Option<SourceKey> {
    let id = ids.get("tmdb").filter(|s| positive(s))?;
    let address = match kind {
        "movie" | "tv" | "anime" => id.clone(),
        "season" | "anime_season" => {
            let path = ids.get("tmdb_order")?;
            super::episodic::parent_path(path, false)?;
            // The response identifies the season, but its links identify the show.
            format!("{path}/{id}")
        }
        _ => return None,
    };
    Some(SourceKey::new(
        "tmdb",
        kind,
        &format!("{address}/watch/providers"),
        "und",
    ))
}

pub struct Address<'a> {
    section: &'static str,
    root: &'a str,
    season: Option<&'a str>,
    id: &'a str,
}

impl<'a> Address<'a> {
    pub fn parse(key: &'a SourceKey) -> Option<Self> {
        let address = key.external.strip_suffix("/watch/providers")?;
        let (root, season, id) = match key.kind.as_str() {
            "season" | "anime_season" => {
                let (order, id) = address.rsplit_once('/')?;
                super::episodic::parent_path(order, false)?;
                let (root, season) = order.split_once('/')?;
                (root, Some(season), id)
            }
            "movie" | "tv" | "anime" => (address, None, address),
            _ => return None,
        };
        positive(id).then_some(Self {
            section: if key.kind == "movie" { "movie" } else { "tv" },
            root,
            season,
            id,
        })
    }

    pub fn path(&self) -> String {
        let mut path = format!("{}/{}", self.section, self.root);
        if let Some(n) = self.season {
            path.push_str(&format!("/season/{n}"));
        }
        path + "/watch/providers"
    }

    pub fn facts(&self, data: &Value) -> Option<Facts> {
        if data["id"].as_u64()?.to_string() != self.id {
            return None;
        }
        let mut ids = Claims::from([("tmdb".into(), self.id.to_owned())]);
        let watch = match self.season {
            Some(n) => {
                ids.insert("tmdb_order".into(), format!("{}/{n}", self.root));
                normalize_season(data, self.root, self.id)?
            }
            None => normalize(data, self.section, self.id)?,
        };
        Some(Facts {
            ids,
            watch: Some(watch),
            ..Default::default()
        })
    }
}

pub fn valid_region(value: &str) -> bool {
    value.len() == 2 && value.bytes().all(|c| c.is_ascii_uppercase())
}

// Match only provider-owned title routes. Channel subscriptions sold by other
// stores have different IDs even when the displayed names are very similar.
fn title_page(raw: &str) -> Option<(&'static [&'static str], String)> {
    let url = reqwest::Url::parse(raw).ok()?;
    if raw.len() > 1024
        || url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let path: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .strip_prefix('/')?
        .split('/')
        .collect();
    let slug = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let providers: &'static [&'static str] =
        match (host.strip_prefix("www.").unwrap_or(host), path.as_slice()) {
            ("netflix.com", ["title", id]) if positive(id) => &["8", "1796"],
            ("tv.apple.com", ["show" | "movie", id] | ["show" | "movie", _, id])
                if id.strip_prefix("umc.cmc.").is_some_and(slug) =>
            {
                &["350"]
            }
            ("disneyplus.com", ["series" | "movies", name, id]) if slug(name) && slug(id) => {
                &["337"]
            }
            ("disneyplus.com", ["browse", id])
                if id
                    .strip_prefix("entity-")
                    .is_some_and(|s| uuid::Uuid::try_parse(s).is_ok()) =>
            {
                &["337"]
            }
            ("primevideo.com", ["detail", id] | ["detail", _, id]) if slug(id) => {
                &["9", "119", "2100"]
            }
            ("crunchyroll.com", ["series", id, name]) if slug(id) && slug(name) => &["283"],
            ("hulu.com", ["series" | "movie", name]) if slug(name) => &["15"],
            ("play.max.com" | "play.hbomax.com", ["show" | "movie", id])
                if uuid::Uuid::try_parse(id).is_ok() =>
            {
                &["1899"]
            }
            ("dr.dk", ["drtv", "serie" | "program", name]) if slug(name) => &["620"],
            ("play.tv2.dk", ["serie" | "film", name]) if slug(name) => &["383", "431"],
            _ => return None,
        };
    Some((providers, url.into()))
}

pub fn apply_title_links(watch: &mut WatchAvailability, detail: &Detail) {
    let pages = match detail {
        Detail::Movie(m) => [m.homepage.as_deref(), None],
        Detail::Tv(s) | Detail::Anime(s) => [
            s.homepage.as_deref(),
            s.broadcast
                .as_ref()
                .and_then(|b| b.official_site.as_deref()),
        ],
        _ => return,
    };
    for (ids, url) in pages.into_iter().flatten().filter_map(title_page) {
        for id in ids {
            if let Some(provider) = watch.providers.get_mut(*id) {
                provider.title_url.get_or_insert_with(|| url.clone());
            }
        }
    }
}

/// An appended result satisfies a section request in any language, including
/// when TMDb reported that no markets currently have offers.
pub async fn fresh<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    id: uuid::Uuid,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM source_record WHERE entity_id=$1 AND provider='tmdb'
         AND state='ready' AND fresh_until>now() AND coalesce(facts,document) ? 'watch')",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

fn watch_url(raw: &str, section: &str, id: &str, region: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if raw.len() > 2048
        || url.scheme() != "https"
        || url.host_str() != Some("www.themoviedb.org")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || url.query()? != format!("locale={region}")
    {
        return None;
    }
    let item = url
        .path()
        .strip_prefix(&format!("/{section}/"))?
        .strip_suffix("/watch")?;
    if item.contains('/') || item.split('-').next() != Some(id) {
        return None;
    }
    Some(url.into())
}

pub fn normalize(data: &Value, section: &str, id: &str) -> Option<WatchAvailability> {
    parse(data, section, id, id)
}

pub fn normalize_season(data: &Value, series: &str, season_id: &str) -> Option<WatchAvailability> {
    parse(data, "tv", series, season_id)
}

fn parse(data: &Value, section: &str, root: &str, id: &str) -> Option<WatchAvailability> {
    let results = data["results"].as_object()?;
    if !positive(id)
        || results.len() > 300
        || data
            .get("id")
            .is_some_and(|v| v.as_u64().map(|n| n.to_string()).as_deref() != Some(id))
    {
        return None;
    }
    let mut watch = WatchAvailability {
        attribution: "JustWatch".into(),
        providers: BTreeMap::new(),
        regions: BTreeMap::new(),
    };
    for (code, v) in results {
        if !valid_region(code) {
            continue;
        }
        let Some(url) = v["link"]
            .as_str()
            .and_then(|s| watch_url(s, section, root, code))
        else {
            continue;
        };
        let mut offers = BTreeMap::new();
        for kind in KINDS {
            let category = if kind == "stream" { "flatrate" } else { kind };
            let mut sorted = Vec::new();
            for item in list(&v[category]).iter().take(250) {
                let Some(provider) = item["provider_id"].as_u64().filter(|n| *n > 0) else {
                    continue;
                };
                let Some(name) = text(&item["provider_name"]).filter(|s| s.len() <= 256) else {
                    continue;
                };
                let logo_path = text(&item["logo_path"]).filter(|path| {
                    path.len() > 1
                        && path.starts_with('/')
                        && path.len() <= 255
                        && !path.contains("..")
                        && path[1..]
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                });
                watch
                    .providers
                    .entry(provider.to_string())
                    .or_insert(WatchProvider {
                        name,
                        logo_path,
                        title_url: None,
                    });
                sorted.push((
                    item["display_priority"].as_u64().unwrap_or(u64::MAX),
                    provider,
                ));
            }
            if !sorted.is_empty() {
                sorted.sort_unstable();
                let mut seen = BTreeSet::new();
                offers.insert(
                    kind.into(),
                    sorted
                        .into_iter()
                        .filter(|(_, p)| seen.insert(*p))
                        .map(|(_, p)| p.to_string())
                        .collect(),
                );
            }
        }
        if !offers.is_empty() {
            watch
                .regions
                .insert(code.clone(), WatchRegion { url, offers });
        }
    }
    // A malformed nonempty response cannot erase the last good data.
    (results.is_empty() || !watch.regions.is_empty()).then_some(watch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_links_require_an_official_title_route() {
        for (page, provider) in [
            ("https://www.netflix.com/title/12345", "8"),
            ("https://tv.apple.com/show/umc.cmc.1234", "350"),
            ("https://www.disneyplus.com/series/the-title/abcd", "337"),
            ("https://www.crunchyroll.com/series/G01234/the-title", "283"),
            ("https://www.dr.dk/drtv/serie/example_123", "620"),
        ] {
            let (providers, saved) = title_page(page).unwrap();
            assert!(providers.contains(&provider));
            assert_eq!(saved, page);
        }
        for page in [
            "http://www.netflix.com/title/1",
            "https://netflix.com.example.org/title/1",
            "https://user@www.netflix.com/title/1",
            "https://www.netflix.com:8080/title/1",
            "https://www.netflix.com/title/1?next=example",
            "https://www.netflix.com/title/not-an-id",
            "https://www.netflix.com/",
            "https://tv.apple.com/show/redirect",
            "https://example.org/title/1",
        ] {
            assert!(title_page(page).is_none(), "{page}");
        }
    }

    #[test]
    fn season_urls_use_the_parent_series_and_the_payload_uses_the_season_id() {
        let response = serde_json::json!({"id":91,"results":{
            "DK":{"link":"https://www.themoviedb.org/tv/90-show/watch?locale=DK",
                  "flatrate":[{"provider_name":"Example","provider_id":8}]}
        }});
        assert!(normalize_season(&response, "90", "91").is_some());
        assert!(normalize_season(&response, "90", "90").is_none());
        assert!(normalize_season(&response, "91", "91").is_none());
        assert!(
            key(
                "anime_season",
                &Claims::from([("thexem_order".into(), "90/2".into())])
            )
            .is_none()
        );
    }
}
