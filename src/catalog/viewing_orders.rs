//! Viewing orders of franchises: release order, story order and the like.
//! They come from a repository of packs and from our own files, and every
//! title is resolved to one of our items.

mod pack;
mod read;
mod resolve;
mod source;
mod store;

pub(crate) use read::all;
pub(crate) use resolve::NotRead;
pub(crate) use store::{Written, ask, sync, wake, write};
