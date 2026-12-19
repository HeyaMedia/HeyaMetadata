//! Logo cards for studios and networks from two community image sets. Only
//! names and paths are bundled. The images load through the preview cache.
use super::*;
use crate::catalog::model::Link;
use reqwest::Url;
use std::{collections::HashMap, sync::OnceLock};

const NETWORKS: &str = "https://raw.githubusercontent.com/Entree3k/Jellyfin/main/studios";
const STUDIOS: &str = "https://raw.githubusercontent.com/Kometa-Team/Default-Images/master/studio";

#[derive(Default)]
struct Index {
    networks: HashMap<String, String>,
    studios: HashMap<String, String>,
    tmdb: HashMap<&'static str, String>,
}

fn key(name: &str) -> String {
    name.to_lowercase()
        .replace('&', "and")
        .replace('+', "plus")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// A second, looser key: "Twentieth Century-Fox Productions" and
/// "20th Century Fox" agree once trailing company words are dropped.
fn loose(name: &str) -> String {
    const TAIL: [&str; 14] = [
        "productions",
        "production",
        "pictures",
        "picture",
        "films",
        "film",
        "studios",
        "studio",
        "entertainment",
        "company",
        "inc",
        "llc",
        "ltd",
        "co",
    ];
    let lower = name
        .to_lowercase()
        .replace("twentieth", "20th")
        .replace('-', " ");
    let mut words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '&' && c != '+')
        .filter(|w| !w.is_empty())
        .collect();
    while words.len() > 1 && words.last().is_some_and(|w| TAIL.contains(w)) {
        words.pop();
    }
    key(&words.join(" "))
}

fn index() -> &'static Index {
    static INDEX: OnceLock<Index> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = Index::default();
        for line in include_str!("studios.tsv").lines() {
            let mut cols = line.split('\t');
            let (Some(set), Some(name)) = (cols.next(), cols.next()) else {
                continue;
            };
            let id = cols.next().unwrap_or_default();
            let (base, stem, file) = match set {
                "network" => (NETWORKS, name, Some("thumb.webp")),
                "studio" => (STUDIOS, name.rsplit_once('.').map_or(name, |s| s.0), None),
                _ => continue,
            };
            // Path segments are percent-encoded, so a name cannot leave its folder.
            let Ok(mut url) = Url::parse(base) else {
                continue;
            };
            url.path_segments_mut().unwrap().push(name).extend(file);
            let url = url.to_string();
            if !id.is_empty() {
                index.tmdb.insert(id, url.clone());
            }
            let map = if set == "network" {
                &mut index.networks
            } else {
                &mut index.studios
            };
            map.entry(key(stem)).or_insert(url.clone());
            map.entry(format!("~{}", loose(stem))).or_insert(url);
        }
        index
    })
}

/// The source of a logo card for a studio or network, if either set has one.
/// A network matches its TMDB network ID first. A studio prefers the studio set.
pub(super) fn logo(relation: &str, name: &str, network: Option<&str>) -> Option<&'static String> {
    let index = index();
    let (exact, near) = (key(name), format!("~{}", loose(name)));
    let (first, second) = if relation == "network" {
        (&index.networks, &index.studios)
    } else {
        (&index.studios, &index.networks)
    };
    network
        .filter(|_| relation == "network")
        .and_then(|id| index.tmdb.get(id))
        .or_else(|| first.get(&exact))
        .or_else(|| second.get(&exact))
        .or_else(|| first.get(&near))
        .or_else(|| second.get(&near))
}

/// The card itself: the logo, or the name's initials when neither set has one.
pub(super) fn card(relation: &str, name: &str, network: Option<&str>) -> String {
    match logo(relation, name, network) {
        Some(url) => format!(
            r#"<span class="logo-card"><img src="{}" alt="" loading="lazy"></span>"#,
            esc(&cache::display(url.clone()))
        ),
        None => {
            let initials: String = name
                .split_whitespace()
                .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
                .take(2)
                .collect();
            format!(
                r#"<span class="logo-card plain" aria-hidden="true">{}</span>"#,
                esc(&initials.to_uppercase())
            )
        }
    }
}

/// A studio or network on a record page, linking to its own page.
pub(super) fn tile(link: &Link) -> String {
    let target = link.target.as_ref().filter(|t| t.scheme == "tmdb");
    let card = card(
        &link.relation,
        &link.title,
        target.map(|t| t.value.as_str()),
    );
    let name = esc(&link.title);
    match target.and_then(|t| companies::href(&t.kind, &t.value)) {
        Some(href) => format!(r#"<li><a href="{href}">{card}<b>{name}</b></a></li>"#),
        None => format!(r#"<li><span>{card}<b>{name}</b></span></li>"#),
    }
}
