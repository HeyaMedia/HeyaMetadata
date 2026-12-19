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
    pub detail: Option<Detail>,
}

impl Facts {
    // Without an explicit removal marker, an omitted section is not a deletion.
    // Reject destructive partial refreshes rather than inventing a mixed snapshot.
    pub fn loses_sections(&self, old: &Self) -> bool {
        (old.detail.is_some() && self.detail.is_none())
            || (old.title.is_some() && self.title.is_none())
            || (old.date.is_some() && self.date.is_none())
            || (old.original_title.is_some() && self.original_title.is_none())
            || (!old.descriptions.is_empty() && self.descriptions.is_empty())
            || (!old.genres.is_empty() && self.genres.is_empty())
            || (!old.artwork.is_empty() && self.artwork.is_empty())
            || (old.watch.is_some() && self.watch.is_none())
            || (!old.album_covers.is_empty() && self.album_covers.is_empty())
            || (!old.ratings.is_empty() && self.ratings.is_empty())
            || {
                let present: std::collections::BTreeSet<_> =
                    self.links.iter().map(|l| &l.relation).collect();
                old.links.iter().any(|l| !present.contains(&l.relation))
            }
    }
}
