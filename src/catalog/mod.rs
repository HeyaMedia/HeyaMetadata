//! Shared identities, typed source observations and locally rebuilt answers.
pub mod access;
pub mod anime;
pub mod anime_sources;
mod books;
pub(crate) mod bulk;
pub mod candidates;
pub mod commands;
mod coverage;
mod crosswalk;
pub mod discography;
pub(crate) mod documents;
pub(crate) mod enrichment;
pub mod episodic;
pub mod extras;
pub(crate) mod find;
pub mod fingerprint;
pub mod flows;
pub mod found;
pub mod lookup;
pub mod model;
pub mod music;
pub mod optional;
mod orders;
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
// Not stored or served yet: the tables wait for approval.
#[allow(dead_code, unused_imports)]
mod viewing_orders;
pub mod watch;

pub(crate) type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
