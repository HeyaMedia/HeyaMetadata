pub use heya_metadata_api::model::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// An adapter returns only the facts it owns. The stored document excludes transport
// metadata, cookies, full upstream bodies, timestamps and credentials.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Facts {
    pub ids: Claims,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub aliases: Vec<String>,
    pub titles: Claims,
    pub descriptions: Claims,
    pub date: Option<String>,
    pub genres: Vec<String>,
    #[serde(default)]
    pub lyrics: Option<Lyrics>,
    #[serde(default)]
    pub metrics: BTreeMap<String, u64>,
    pub ratings: Vec<Rating>,
    pub artwork: Vec<Image>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchAvailability>,
    /// Covers on an artist resource belong to exact MusicBrainz release groups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub album_covers: BTreeMap<String, Image>,
    pub links: Vec<Link>,
    /// What a store calls the release that its own answer is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_type: Option<String>,
    pub detail: Option<Detail>,
}

impl Facts {}
