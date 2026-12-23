//! Answers from the published mirror. A batch never changes once it is
//! published, and every query names its batches, so an answer stays right for
//! as long as its query is asked. A new manifest makes new queries.

use super::columnar::Mirror;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

// Two generations of this size at most. The older is dropped when the newer
// fills, and whatever is still in use moves over first.
const GENERATION: usize = 24 << 20;
const LARGEST: usize = 1 << 20;

#[derive(Default)]
struct Kept {
    young: HashMap<Key, Arc<str>>,
    old: HashMap<Key, Arc<str>>,
    bytes: usize,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

pub(super) type Key = [u8; 32];

pub(super) fn key<'a>(parts: impl IntoIterator<Item = &'a str>) -> Key {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

pub(super) fn get(key: &Key) -> Option<Arc<str>> {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = kept.get_or_insert_default();
    if let Some(value) = kept.young.get(key) {
        return Some(value.clone());
    }
    let value = kept.old.get(key)?.clone();
    insert(kept, *key, value.clone());
    Some(value)
}

pub(super) fn put(key: Key, value: &str) {
    if value.len() > LARGEST {
        return;
    }
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    insert(kept.get_or_insert_default(), key, value.into());
}

fn insert(kept: &mut Kept, key: Key, value: Arc<str>) {
    // The key and the map's own space count too, for the many empty answers.
    kept.bytes += value.len() + 96;
    kept.young.insert(key, value);
    if kept.bytes > GENERATION {
        kept.old = std::mem::take(&mut kept.young);
        kept.bytes = 0;
    }
}

impl Mirror {
    /// A query of the mirror's tables only, and of nothing that changes with
    /// time. Asked of ClickHouse once.
    pub(super) async fn answer(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        limit: usize,
    ) -> Result<Arc<str>> {
        // A batch still being imported has no version and can grow.
        let key = (self.version > 0)
            .then(|| key(std::iter::once(sql).chain(params.iter().flat_map(|(n, v)| [*n, *v]))));
        if let Some(found) = key.as_ref().and_then(get) {
            return Ok(found);
        }
        let text = self.db.query_with_limit(sql, params, vec![], limit).await?;
        if let Some(key) = key {
            put(key, &text);
        }
        Ok(text.into())
    }
}
