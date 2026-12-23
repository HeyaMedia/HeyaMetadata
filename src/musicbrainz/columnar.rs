//! Read back ClickHouse batches, for `compare-postgres` alone.
use super::direct::Manifest;
use crate::archive::ClickHouse;
use anyhow::{Result, ensure};
use uuid::Uuid;

pub(super) fn ids(items: impl Iterator<Item = Uuid>) -> String {
    items
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) struct Archived {
    pub(super) db: ClickHouse,
    pub(super) batches: String,
}

impl Archived {
    pub(super) fn from_manifest(db: ClickHouse, state: &Manifest) -> Result<Self> {
        ensure!(!state.batches.is_empty(), "empty publication manifest");
        Ok(Self {
            db,
            batches: ids(state.batches.iter().map(|b| b.id)),
        })
    }
}
