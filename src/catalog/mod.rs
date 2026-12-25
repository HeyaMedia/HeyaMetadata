//! Shared identities, typed source observations and locally rebuilt answers.
pub mod access;
pub mod anime;
pub mod anime_sources;
pub(crate) mod artist_join;
mod books;
pub(crate) mod bulk;
pub mod candidates;
pub mod commands;
mod coverage;
mod crosswalk;
pub mod discography;
pub(crate) mod documents;
mod edition_title;
pub(crate) mod editions;
pub(crate) mod enrichment;
pub mod episodic;
pub mod extras;
pub(crate) mod find;
pub mod fingerprint;
pub mod flows;
pub mod found;
pub mod lookup;
pub mod model;
pub(crate) mod move_albums;
/// The proof is not yet read by the matching: the lookup comes next.
#[allow(dead_code)]
pub mod music;
pub mod optional;
mod orders;
pub(crate) mod pages;
pub(crate) mod people;
mod proof;
pub(crate) mod read;
pub mod recordings;
pub(crate) mod save;
pub mod screen;
mod seed;
pub(crate) mod store_search;
pub mod suggestions;
pub mod sync;
pub mod tracklist;
pub(crate) mod translations;
mod tvdb;
pub mod tvmaze;
pub(crate) mod viewing_orders;
pub mod watch;

pub(crate) type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
