//! The two file formats and the franchise they both become.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, de};
use std::collections::BTreeMap;

/// The repository of packs, as the provider of an order.
pub const PACKS: &str = "jellyfin-doomsday";
/// Our own files, as the provider of an order.
pub const OWN: &str = "heya";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Medium {
    Movie,
    Tv,
}

/// A part of one season. A missing end means the rest of the season.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Episodes {
    pub from: u32,
    pub to: Option<u32>,
}

/// A title as a file names it. Packs carry more fields, which are not read.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Title {
    #[serde(rename = "type")]
    pub medium: Medium,
    pub title: String,
    pub year: i32,
    pub tmdb: Option<u64>,
    pub imdb: Option<String>,
    pub tvdb: Option<u64>,
    #[serde(default)]
    pub seasons: Vec<u32>,
    #[serde(default, alias = "episodeRange")]
    pub episodes: Option<Episodes>,
}

impl Title {
    fn check(&self) -> Result<()> {
        ensure!(!self.title.trim().is_empty(), "a title is empty");
        ensure!(
            self.tmdb.is_some() || self.imdb.is_some() || self.tvdb.is_some(),
            "{} has no ID",
            self.title
        );
        ensure!(
            self.medium == Medium::Tv || (self.seasons.is_empty() && self.episodes.is_none()),
            "{} is a movie with seasons",
            self.title
        );
        if let Some(range) = self.episodes {
            ensure!(
                self.seasons.len() == 1,
                "{} has an episode range without exactly one season",
                self.title
            );
            ensure!(
                range.from > 0 && range.to.is_none_or(|to| to >= range.from),
                "{} has an empty episode range",
                self.title
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    /// Where the order comes from: [`PACKS`] or [`OWN`].
    pub provider: &'static str,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub titles: Vec<Title>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Franchise {
    pub key: String,
    pub name: String,
    /// Where the file came from: `packs@<commit>` or `viewing-orders`.
    pub source: String,
    /// Release order first, then as the file lists them.
    pub orders: Vec<Order>,
}

#[derive(Deserialize)]
struct Route {
    name: String,
    description: Option<String>,
    keys: Vec<String>,
}

#[derive(Deserialize)]
struct Node {
    key: String,
    #[serde(flatten)]
    title: Title,
}

#[derive(Deserialize)]
struct Pack {
    id: String,
    name: String,
    nodes: Vec<Node>,
    #[serde(deserialize_with = "in_file_order")]
    routes: Vec<(String, Route)>,
}

/// An object's members in the order the file has them.
fn in_file_order<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<(String, Route)>, D::Error> {
    struct Members;
    impl<'de> de::Visitor<'de> for Members {
        type Value = Vec<(String, Route)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object of routes")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut members = Vec::new();
            while let Some(member) = map.next_entry()? {
                members.push(member);
            }
            Ok(members)
        }
    }
    input.deserialize_map(Members)
}

/// One of our own files.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Own {
    key: String,
    name: String,
    titles: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    orders: Vec<OwnOrder>,
}

/// The fields of a title in our files. A misspelt one must not pass, as a lost
/// range would make a few episodes into a whole season.
const FIELDS: [&str; 8] = [
    "type", "title", "year", "tmdb", "imdb", "tvdb", "seasons", "episodes",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnOrder {
    key: String,
    name: String,
    description: Option<String>,
    entries: Vec<String>,
}

pub(super) fn from_pack(body: &[u8], source: &str) -> Result<Franchise> {
    let pack: Pack = serde_json::from_slice(body)?;
    let mut titles = BTreeMap::new();
    for node in pack.nodes {
        ensure!(
            titles.insert(node.key.clone(), node.title).is_none(),
            "two titles have the key {}",
            node.key
        );
    }
    let routes = pack.routes.into_iter();
    build(
        pack.id,
        pack.name,
        source,
        PACKS,
        titles,
        routes.map(|(key, route)| (key, route.name, route.description, route.keys)),
    )
}

pub(super) fn from_own(body: &str, source: &str) -> Result<Franchise> {
    let file: Own = serde_saphyr::from_str(body)?;
    let mut titles = BTreeMap::new();
    for (key, fields) in file.titles {
        if let Some(field) = fields.keys().find(|f| !FIELDS.contains(&f.as_str())) {
            anyhow::bail!("title {key} has the unknown field {field}");
        }
        let title =
            serde_json::from_value(fields.into()).with_context(|| format!("title {key}"))?;
        titles.insert(key, title);
    }
    let orders = file.orders.into_iter();
    build(
        file.key,
        file.name,
        source,
        OWN,
        titles,
        orders.map(|order| (order.key, order.name, order.description, order.entries)),
    )
}

fn build(
    key: String,
    name: String,
    source: &str,
    provider: &'static str,
    titles: BTreeMap<String, Title>,
    orders: impl Iterator<Item = (String, String, Option<String>, Vec<String>)>,
) -> Result<Franchise> {
    for title in titles.values() {
        title.check()?;
    }
    let mut built: Vec<Order> = Vec::new();
    for (key, name, description, keys) in orders {
        ensure!(
            built
                .iter()
                .all(|order| order.key != key && order.name != name),
            "two orders have the key {key} or the name {name}"
        );
        let titles = keys
            .iter()
            .map(|title| {
                titles
                    .get(title)
                    .cloned()
                    .with_context(|| format!("order {key} names the unknown title {title}"))
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(!titles.is_empty(), "order {key} is empty");
        built.push(Order {
            provider,
            key,
            name,
            description,
            titles,
        });
    }
    ensure!(!built.is_empty(), "no orders");
    built.sort_by_key(|order| order.key != "release");
    Ok(Franchise {
        key,
        name,
        source: source.into(),
        orders: built,
    })
}
