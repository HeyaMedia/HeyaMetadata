//! Shared identities, typed source observations and locally rebuilt answers.
pub mod anime;
pub mod anime_sources;
pub mod candidates;
pub mod commands;
mod coverage;
pub mod discography;
pub mod episodic;
pub mod extras;
pub mod fingerprint;
pub mod flows;
pub mod lookup;
mod merge;
pub mod model;
pub mod music;
pub mod optional;
mod orders;
pub mod recordings;
pub mod relations;
pub mod screen;
mod seed;
mod store;
pub mod suggestions;
pub mod sync;
pub mod tracklist;
pub mod tvmaze;
pub mod watch;

pub use store::*;
