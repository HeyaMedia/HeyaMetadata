//! Viewing orders of franchises: release order, story order and the like.
//! They come from a repository of packs and from our own files, and every
//! title is resolved to one of our items. Nothing is stored yet.

mod pack;
mod resolve;
mod source;

pub use pack::{Episodes, Franchise, Medium, Order, Title};
pub use resolve::{Entry, Item, NotRead, Refusal, Resolved, ResolvedOrder, Target, resolve};
pub use source::{Packs, download, merge, own};
