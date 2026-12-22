//! Image references for visible artist cards only. Never copy a release
//! cover into the artist's record or resolve a storefront by name.
use super::Mirror;
use crate::{
    catalog::{model::Link, music},
    musicbrainz::columnar::ids,
};
use anyhow::Result;
use lru::LruCache;
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone, Copy, Default)]
pub(crate) struct ArtistPreview {
    pub deezer: Option<u64>,
    pub group: Option<Uuid>,
}

// Keep both hits and misses until a publication or date change. A repeated
// page should not reread compressed artist documents to discover the same URLs.
type Recent = LruCache<(u64, u64, Uuid), ArtistPreview>;
static RECENT: LazyLock<Mutex<Recent>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())));

impl Mirror {
    pub(crate) async fn artist_previews(
        &self,
        artists: &[Uuid],
    ) -> Result<HashMap<Uuid, ArtistPreview>> {
        let day = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86400;
        let key = |id| (self.version, day, id);
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        {
            let mut recent = RECENT.lock().unwrap();
            for &id in artists {
                if let Some(&hint) = recent.get(&key(id)) {
                    found.insert(id, hint);
                } else {
                    missing.push(id);
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let selected = ids(missing.into_iter());
        let rank = self.existing_rank(day).await?;
        let (cover, join) = match &rank {
            Some(rank) => (
                "r.cover_group",
                format!(
                    "LEFT ANY JOIN (SELECT mbid,cover_group {} AND mbid IN ({selected})) r USING (mbid)",
                    rank.rows()
                ),
            ),
            None => ("NULL", String::new()),
        };
        // Select the latest published version before inspecting relationships.
        // Omitted or conflicting links in that version retire earlier ones.
        let sql = format!(
            "SELECT a.mbid,{cover},l.links
             FROM (SELECT mbid,sequence FROM heya_mb_item
                   PREWHERE kind='artist' AND mbid IN ({selected}) AND batch IN ({0})
                   ORDER BY sequence DESC LIMIT 1 BY mbid) a
             LEFT ANY JOIN (SELECT source AS mbid,sequence,groupArray((toString(type),target_name)) AS links
                   FROM heya_mb_link
                   WHERE source_kind='artist' AND source IN ({selected}) AND batch IN ({0})
                     AND target_kind='url' AND position(target_name,'deezer.com/')>0
                   GROUP BY source,sequence) l USING (mbid,sequence) {join}
             SETTINGS max_threads=3 FORMAT JSONCompactEachRow",
            self.batches
        );
        let text = self.db.query(&sql, &[], vec![]).await?;
        for line in text.lines() {
            let (id, group, urls): (Uuid, Option<Uuid>, Vec<(String, String)>) =
                serde_json::from_str(line)?;
            let links: Vec<_> = urls
                .into_iter()
                .map(|(role, title)| Link {
                    relation: "url".into(),
                    role: Some(role),
                    title,
                    ..Default::default()
                })
                .collect();
            let hint = ArtistPreview {
                deezer: music::crosswalks("artist", &links)
                    .get("deezer")
                    .and_then(|id| id.parse().ok()),
                group: group.filter(|id| !id.is_nil()),
            };
            if rank.is_some() {
                RECENT.lock().unwrap().put(key(id), hint);
            }
            found.insert(id, hint);
        }
        Ok(found)
    }
}
