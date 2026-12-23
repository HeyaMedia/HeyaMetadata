//! Complete documents: an artist with every album, edition and song, a series
//! with every season and episode, a movie. A media server reads one and needs
//! nothing else for that part of its library.
//!
//! The version of a document comes from the IDs and revisions of everything in
//! it. Its address never holds other bytes, so any cache can keep it forever.
use super::{bulk, model::Edition, read};
use anyhow::{Context, Result};
use flate2::{Compression, write::GzEncoder};
use futures_util::{StreamExt, TryStreamExt, stream};
use heya_metadata_api::{CatalogBundle, DocumentAddress};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// A document with more records than this is not made again for each new one.
const LARGE: usize = 300;
/// An artist with more than this is split: each album is its own document.
const MOST: usize = 8_000;
/// What a document holds is looked up again after this.
const KNOWN_FOR: Duration = Duration::from_secs(300);
/// Providers answer one after another. Changes of one document within this
/// time go out together.
pub(crate) const SETTLES: Duration = Duration::from_secs(20);
const KNOWN: usize = 4_000;
/// Records that are read in one step, and steps at the same time.
const STEP: usize = 100;
const STEPS: usize = 5;
/// Changes with the format, so that old files are not served.
const FORMAT: &str = "1";

/// What one document holds, without its records.
struct Plan {
    root: Uuid,
    version: String,
    /// Item, public ID and revision, ordered by item.
    items: Vec<(i32, Uuid, i64)>,
    /// Too much for one document, so this one holds only the root.
    split: bool,
    made: Instant,
}

impl Plan {
    fn revision(&self, item: i32) -> Option<i64> {
        let at = self.items.binary_search_by_key(&item, |i| i.0).ok()?;
        Some(self.items[at].2)
    }
}

static PLANS: LazyLock<Mutex<HashMap<i32, Arc<Plan>>>> = LazyLock::new(Mutex::default);

fn plans() -> std::sync::MutexGuard<'static, HashMap<i32, Arc<Plan>>> {
    PLANS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Only records with facts of their own. A name that something else mentions
/// is looked up when it is asked for.
macro_rules! published {
    () => {
        "(EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
          OR EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND s.state='ready'))"
    };
}

const ARTIST: &str = "WITH credit AS MATERIALIZED (
        SELECT DISTINCT artist_credit_id FROM artist_credit_names WHERE artist_id=$1),
     album AS MATERIALIZED (
        SELECT a.item_id FROM credit JOIN albums a USING(artist_credit_id) LIMIT $2),
     edition AS MATERIALIZED (
        SELECT r.item_id FROM album JOIN releases r ON r.album_id=album.item_id
        UNION SELECT r.item_id FROM credit JOIN releases r USING(artist_credit_id) LIMIT $2),
     song AS MATERIALIZED (
        SELECT t.song_id FROM edition JOIN tracks t ON t.release_id=edition.item_id
        UNION SELECT s.item_id FROM credit JOIN songs s USING(artist_credit_id) LIMIT $2)
     SELECT id FROM (SELECT $1 AS id UNION SELECT item_id FROM album
         UNION SELECT item_id FROM edition UNION SELECT song_id FROM song) x
     ORDER BY id LIMIT $2";

const ALBUM: &str = "WITH edition AS MATERIALIZED (
        SELECT item_id FROM releases WHERE album_id=$1 OR item_id=$1 LIMIT $2),
     song AS MATERIALIZED (
        SELECT DISTINCT t.song_id FROM edition JOIN tracks t ON t.release_id=edition.item_id
        LIMIT $2)
     SELECT id FROM (SELECT $1 AS id UNION SELECT item_id FROM edition
         UNION SELECT song_id FROM song) x
     ORDER BY id LIMIT $2";

const SHOW: &str = "SELECT id FROM (SELECT $1 AS id
         UNION SELECT item_id FROM seasons WHERE show_id=$1
         UNION SELECT e.item_id FROM seasons n JOIN episodes e ON e.season_id=n.item_id
             WHERE n.show_id=$1) x
     ORDER BY id LIMIT $2";

/// The public IDs and revisions of these items, in their order. Reading them
/// is mostly waiting for the disk, so many small steps run at the same time.
async fn revisions(pool: &PgPool, ids: &[i32]) -> Result<Vec<(i32, Uuid, i64)>> {
    static STEPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
    let steps: Vec<Vec<(i32, Uuid, i64)>> = stream::iter(ids.chunks(100).map(<[i32]>::to_vec))
        .map(|ids| async move {
            let _turn = STEPS.acquire().await?;
            let rows = sqlx::query_as(concat!(
                "SELECT i.id,i.uuid,(extract(epoch from i.changed_at)*1000000)::bigint
                 FROM items i WHERE i.id=ANY($1) AND ",
                published!(),
                " ORDER BY i.id"
            ))
            .bind(ids)
            .fetch_all(pool)
            .await?;
            anyhow::Ok(rows)
        })
        .buffered(8)
        .try_collect()
        .await?;
    Ok(steps.concat())
}

async fn plan(pool: &PgPool, root: i32, uuid: Uuid, kind: &str, newer: bool) -> Result<Arc<Plan>> {
    if !newer && let Some(plan) = plans().get(&root).filter(|p| p.made.elapsed() < KNOWN_FOR) {
        return Ok(plan.clone());
    }
    let sql = match kind {
        "artist" => Some(ARTIST),
        "album" | "release" => Some(ALBUM),
        "show" => Some(SHOW),
        _ => None,
    };
    let mut ids: Vec<i32> = match sql {
        Some(sql) => {
            sqlx::query_scalar(sql)
                .bind(root)
                .bind(MOST as i64 + 1)
                .fetch_all(pool)
                .await?
        }
        None => vec![root],
    };
    let split = ids.len() > MOST;
    if split {
        ids = vec![root];
    }
    let items = revisions(pool, &ids).await?;
    let mut hash = Sha256::new();
    hash.update(FORMAT);
    for (_, id, revision) in &items {
        hash.update(id.as_bytes());
        hash.update(revision.to_be_bytes());
    }
    let version = hash
        .finalize()
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect();
    let plan = Arc::new(Plan {
        root: uuid,
        version,
        items,
        split,
        made: Instant::now(),
    });
    let mut plans = plans();
    if plans.len() >= KNOWN {
        plans.retain(|_, p| p.made.elapsed() < KNOWN_FOR);
        if plans.len() >= KNOWN {
            plans.clear();
        }
    }
    plans.insert(root, plan.clone());
    Ok(plan)
}

/// A saved record, and where to read it.
pub(crate) struct Place {
    pub item: i32,
    pub published: bool,
    /// The revision of the record in that document.
    pub revision: i64,
    pub address: Option<DocumentAddress>,
}

#[derive(sqlx::FromRow)]
struct Owned {
    id: i32,
    uuid: Uuid,
    kind: String,
    revision: i64,
    published: bool,
    /// The artist or series first, then the album.
    owner: Option<i32>,
    owner_uuid: Option<Uuid>,
    owner_kind: Option<String>,
    album: Option<i32>,
    album_uuid: Option<Uuid>,
}

/// Where these records are. When one changed since its document was made, the
/// document is made again once it is as old as `settles` says.
pub(crate) async fn places(
    pool: &PgPool,
    ids: &[Uuid],
    lang: &str,
    settles: impl Fn(Uuid) -> Duration,
) -> Result<HashMap<Uuid, Place>> {
    let rows: Vec<Owned> = sqlx::query_as(concat!(
        "SELECT i.id,i.uuid,i.kind::text AS kind,
            (extract(epoch from i.changed_at)*1000000)::bigint AS revision,",
        published!(),
        " AS published,o.id AS owner,o.uuid AS owner_uuid,o.kind::text AS owner_kind,
            b.id AS album,b.uuid AS album_uuid
         FROM items i
         LEFT JOIN albums a ON a.item_id=i.id
         LEFT JOIN releases r ON r.item_id=i.id
         LEFT JOIN albums ra ON ra.item_id=r.album_id
         LEFT JOIN songs s ON s.item_id=i.id
         LEFT JOIN seasons n ON n.item_id=i.id
         LEFT JOIN episodes e ON e.item_id=i.id
         LEFT JOIN seasons en ON en.item_id=e.season_id
         LEFT JOIN items b ON b.id=r.album_id
         LEFT JOIN items o ON o.id=coalesce(n.show_id,en.show_id,
            (SELECT c.artist_id FROM artist_credit_names c
             WHERE c.artist_credit_id=coalesce(a.artist_credit_id,ra.artist_credit_id,
                r.artist_credit_id,s.artist_credit_id)
             ORDER BY c.position LIMIT 1))
         WHERE i.uuid=ANY($1)"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let settles = &settles;
    stream::iter(rows)
        .map(|row| async move {
            let mut roots = Vec::new();
            if let (Some(id), Some(uuid), Some(kind)) =
                (row.owner, row.owner_uuid, row.owner_kind.as_deref())
            {
                roots.push((id, uuid, kind));
            }
            if let (Some(id), Some(uuid)) = (row.album, row.album_uuid) {
                roots.push((id, uuid, "album"));
            }
            roots.push((row.id, row.uuid, row.kind.as_str()));
            let mut place = Place {
                item: row.id,
                published: row.published,
                revision: row.revision,
                address: None,
            };
            if !row.published {
                return Ok((row.uuid, place));
            }
            for (root, uuid, kind) in roots {
                let mut found = plan(pool, root, uuid, kind, false).await?;
                let held = found.revision(row.id);
                // It is new in there, or the caller waits for its change.
                let wait = match held {
                    None if found.split => Duration::MAX,
                    // Until then the new record has a small document.
                    None if found.items.len() > LARGE => Duration::from_secs(60),
                    None => Duration::from_secs(1),
                    Some(r) if r < row.revision => settles(row.uuid),
                    _ => Duration::MAX,
                };
                if found.made.elapsed() >= wait {
                    found = plan(pool, root, uuid, kind, true).await?;
                }
                if let Some(revision) = found.revision(row.id) {
                    place.revision = revision;
                    place.address = Some(DocumentAddress {
                        id: found.root,
                        language: lang.to_owned(),
                        version: found.version.clone(),
                    });
                    break;
                }
            }
            anyhow::Ok((row.uuid, place))
        })
        .buffer_unordered(12)
        .try_collect()
        .await
}

/// The address on this service. The only place that knows its form.
pub(crate) fn path(address: &DocumentAddress) -> String {
    format!(
        "/v1/documents/{}/{}/{}",
        address.language, address.id, address.version
    )
}

fn file(address: &DocumentAddress) -> PathBuf {
    let id = address.id.simple().to_string();
    // The end of an ID is random for every kind of UUID.
    crate::storage::dir("documents")
        .join(&id[30..])
        .join(format!(
            "{id}-{}-{}.json.gz",
            address.language, address.version
        ))
}

/// The compressed document at an address, or nothing when it has another
/// address by now.
pub(crate) async fn open(pool: &PgPool, address: &DocumentAddress) -> Result<Option<Vec<u8>>> {
    type Locks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static BUILDING: LazyLock<Locks> = LazyLock::new(Mutex::default);
    static ROOM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);
    let path = file(address);
    if let Ok(body) = tokio::fs::read(&path).await {
        return Ok(Some(body));
    }
    // Only an address that is current is built, so nobody can make up work.
    let Some(plan) = current(pool, address.id)
        .await?
        .filter(|plan| plan.version == address.version)
    else {
        return Ok(None);
    };
    let locks = || BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    let turn = locks().entry(path.clone()).or_default().clone();
    let built = async {
        let _turn = turn.lock().await;
        if let Ok(body) = tokio::fs::read(&path).await {
            return Ok(body);
        }
        let _room = ROOM.acquire().await?;
        let started = Instant::now();
        let body = build(pool, address, &plan).await?;
        keep(&path, &body).await?;
        tracing::info!(
            id=%address.id,
            records = plan.items.len(),
            bytes = body.len(),
            duration_ms = started.elapsed().as_millis() as u64,
            "built a document"
        );
        anyhow::Ok(body)
    }
    .await;
    locks().remove(&path);
    built.map(Some)
}

async fn build(pool: &PgPool, address: &DocumentAddress, plan: &Plan) -> Result<Vec<u8>> {
    let lang = &address.language;
    let mut out = GzEncoder::new(Vec::new(), Compression::new(6));
    write!(
        out,
        "{{\"id\":\"{}\",\"language\":{},\"version\":\"{}\",\"items\":[",
        address.id,
        serde_json::to_string(lang)?,
        address.version
    )?;
    let ids: Vec<i32> = plan.items.iter().map(|item| item.0).collect();
    let mut steps = stream::iter(ids.chunks(STEP).map(<[i32]>::to_vec))
        .map(|step| async move { read::records(pool, &step, lang).await })
        .buffered(STEPS);
    let mut first = true;
    while let Some(records) = steps.try_next().await? {
        out = tokio::task::block_in_place(|| -> Result<_> {
            for found in records {
                let edition = Edition {
                    revision: found.revision,
                    available_languages: found.languages,
                    record: found.record,
                };
                let bundle = CatalogBundle {
                    etag: bulk::tag(&edition, lang),
                    edition,
                    links: found.links,
                };
                if !std::mem::take(&mut first) {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut out, &bundle)?;
            }
            Ok(out)
        })?;
    }
    out.write_all(b"]}")?;
    Ok(out.finish()?)
}

/// Write the file whole, then remove the versions that it replaces.
async fn keep(path: &std::path::Path, body: &[u8]) -> Result<()> {
    let dir = path.parent().context("document folder")?;
    tokio::fs::create_dir_all(dir).await?;
    let part = path.with_extension(format!("{}.part", Uuid::new_v4().simple()));
    tokio::fs::write(&part, body).await?;
    tokio::fs::rename(&part, path).await?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some((same, _)) = name.rsplit_once('-') else {
        return Ok(());
    };
    let mut files = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = files.next_entry().await? {
        let other = entry.file_name();
        let other = other.to_string_lossy();
        // A reader may still be on its way to the version before this one.
        let old = entry
            .metadata()
            .await
            .ok()
            .and_then(|m| m.modified().ok()?.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if old && other != name && other.rsplit_once('-').is_some_and(|(o, _)| o == same) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
    Ok(())
}

async fn current(pool: &PgPool, id: Uuid) -> Result<Option<Arc<Plan>>> {
    let known = plans()
        .values()
        .find(|p| p.root == id && p.made.elapsed() < KNOWN_FOR)
        .cloned();
    if known.is_some() {
        return Ok(known);
    }
    let found: Option<(i32, String)> =
        sqlx::query_as("SELECT id,kind::text FROM items WHERE uuid=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some((root, kind)) = found else {
        return Ok(None);
    };
    let plan = plan(pool, root, id, &kind, false).await?;
    Ok((!plan.items.is_empty()).then_some(plan))
}

/// Where a document is now whose version is gone.
pub(crate) async fn moved(
    pool: &PgPool,
    address: &DocumentAddress,
) -> Result<Option<DocumentAddress>> {
    Ok(current(pool, address.id)
        .await?
        .filter(|plan| plan.version != address.version)
        .map(|plan| DocumentAddress {
            version: plan.version.clone(),
            ..address.clone()
        }))
}

/// Remove documents that were written long ago. They are built again when
/// somebody asks.
pub(crate) async fn cleanup() -> Result<()> {
    let Ok(mut folders) = tokio::fs::read_dir(crate::storage::dir("documents")).await else {
        return Ok(());
    };
    while let Some(folder) = folders.next_entry().await? {
        let Ok(mut files) = tokio::fs::read_dir(folder.path()).await else {
            continue;
        };
        while let Some(file) = files.next_entry().await? {
            let age = file.metadata().await?.modified()?.elapsed();
            if age.is_ok_and(|age| age > Duration::from_secs(60 * 24 * 3600)) {
                let _ = tokio::fs::remove_file(file.path()).await;
            }
        }
    }
    Ok(())
}
