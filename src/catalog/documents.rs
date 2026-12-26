//! Complete documents: an artist with every album, edition and song, a series
//! with every season and episode, a movie. A media server reads one and needs
//! nothing else for that part of its library.
//!
//! The version of a document comes from the IDs and revisions of everything in
//! it. Its address never holds other bytes, so any cache can keep it forever.
use super::{
    bulk,
    model::Edition,
    read::{self, Faces},
};
use anyhow::{Context, Result};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use futures_util::{StreamExt, TryStreamExt, stream};
use heya_metadata_api::{CatalogBundle, DocumentAddress};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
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
/// Of so many renewed documents, one is compared with a complete reading.
const CHECK_EVERY: usize = 200;
/// Changes with the format, so that old files are not served. That makes every
/// document again, for every media server: only for what they could not read.
const FORMAT: &str = "1";
/// Beside each document: what links show of its items. Change the number with
/// what that covers.
const FACES: &str = ".faces4";

/// What one document holds, without its records.
#[derive(Clone)]
struct Plan {
    root: Uuid,
    version: String,
    /// Item, public ID and revision, ordered by item.
    items: Vec<(i32, Uuid, i64)>,
    /// Too much for one document, so this one holds only the root.
    split: bool,
    made: Instant,
    seen: Seen,
}

/// How far the change feed was when a plan was made. A MusicBrainz packet can
/// change items that no media server knows, which the feed leaves out.
#[derive(Clone, Copy, sqlx::FromRow)]
struct Seen {
    change: i64,
    oldest: i64,
    packet: Option<i64>,
}

impl Plan {
    /// Kept beside the documents, so that a restart does not have to look up
    /// every revision again.
    fn file(root: Uuid) -> PathBuf {
        let id = root.simple().to_string();
        crate::storage::dir("documents")
            .join(&id[30..])
            .join(format!("{id}.plan"))
    }

    async fn save(&self) -> Result<()> {
        // A few are read as quickly from the database.
        if self.items.len() < 50 {
            return Ok(());
        }
        let mut out = Vec::with_capacity(24 + self.items.len() * 28);
        for number in [
            self.seen.change,
            self.seen.oldest,
            self.seen.packet.unwrap_or(-1),
        ] {
            out.extend(number.to_le_bytes());
        }
        for (item, id, revision) in &self.items {
            out.extend(item.to_le_bytes());
            out.extend(id.as_bytes());
            out.extend(revision.to_le_bytes());
        }
        let path = Self::file(self.root);
        tokio::fs::create_dir_all(path.parent().context("document folder")?).await?;
        let part = path.with_extension(format!("{}.part", Uuid::new_v4().simple()));
        tokio::fs::write(&part, out).await?;
        tokio::fs::rename(&part, path).await?;
        Ok(())
    }

    /// What was kept. Only good as the start of a new plan.
    async fn load(root: Uuid) -> Option<Self> {
        let body = tokio::fs::read(Self::file(root)).await.ok()?;
        let (head, rows) = body.split_at_checked(24)?;
        let number = |bytes: &[u8]| Some(i64::from_le_bytes(bytes.try_into().ok()?));
        let items = rows
            .as_chunks::<28>()
            .0
            .iter()
            .map(|row| {
                Some((
                    i32::from_le_bytes(row[..4].try_into().ok()?),
                    Uuid::from_slice(&row[4..20]).ok()?,
                    number(&row[20..])?,
                ))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            root,
            version: String::new(),
            items,
            split: false,
            made: Instant::now(),
            seen: Seen {
                change: number(&head[..8])?,
                oldest: number(&head[8..16])?,
                packet: Some(number(&head[16..])?).filter(|n| *n >= 0),
            },
        })
    }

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
        concat!(
            "(EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
              OR EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
            crate::sources::has_answer!("s"),
            "))"
        )
    };
}

// More than $2 items are not listed at all. When the albums alone are that many,
// as those of "Various Artists" are, their editions and songs are not read.
const ARTIST: &str = "WITH credit AS MATERIALIZED (
        SELECT DISTINCT artist_credit_id FROM artist_credit_names WHERE artist_id=$1),
     album AS MATERIALIZED (
        SELECT a.item_id FROM credit JOIN albums a USING(artist_credit_id) LIMIT $2),
     edition AS MATERIALIZED (
        SELECT r.item_id FROM album JOIN releases r ON r.album_id=album.item_id
            WHERE (SELECT count(*) FROM album)<$2
        UNION SELECT r.item_id FROM credit JOIN releases r USING(artist_credit_id)
            WHERE (SELECT count(*) FROM album)<$2 LIMIT $2),
     song AS MATERIALIZED (
        SELECT t.song_id FROM edition JOIN tracks t ON t.release_id=edition.item_id
            WHERE (SELECT greatest((SELECT count(*) FROM album),(SELECT count(*) FROM edition)))<$2
        UNION SELECT s.item_id FROM credit JOIN songs s USING(artist_credit_id)
            WHERE (SELECT greatest((SELECT count(*) FROM album),(SELECT count(*) FROM edition)))<$2
        LIMIT $2)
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

/// The items that changed after this place in the feed, or nothing when they
/// are too many to be worth it.
async fn changed_since(pool: &PgPool, change: i64) -> Result<Option<HashSet<Uuid>>> {
    const MANY: usize = 20_000;
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT item_uuid FROM changes WHERE id>$1 ORDER BY id LIMIT $2")
            .bind(change)
            .bind(MANY as i64)
            .fetch_all(pool)
            .await?;
    Ok((ids.len() < MANY).then(|| ids.into_iter().collect()))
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
    let seen: Seen = sqlx::query_as(
        "SELECT last_change AS change,oldest_change AS oldest,
            (SELECT (extract(epoch from max(applied_at))*1000000)::bigint
             FROM musicbrainz_updates) AS packet
         FROM service",
    )
    .fetch_one(pool)
    .await?;
    // Most of what an earlier plan holds is as it was. The feed says what not.
    let known = plans().get(&root).cloned();
    let before = match known {
        Some(plan) => Some(plan),
        None => Plan::load(uuid).await.map(Arc::new),
    };
    let changed = match &before {
        Some(old) if old.seen.packet == seen.packet && old.seen.change >= seen.oldest => {
            changed_since(pool, old.seen.change).await?
        }
        _ => None,
    };
    let items = match (&before, changed) {
        (Some(old), Some(changed)) => {
            let (mut items, mut unknown) = (Vec::with_capacity(ids.len()), Vec::new());
            for id in ids {
                match old.items.binary_search_by_key(&id, |i| i.0) {
                    Ok(at) if !changed.contains(&old.items[at].1) => items.push(old.items[at]),
                    _ => unknown.push(id),
                }
            }
            items.extend(revisions(pool, &unknown).await?);
            items.sort_unstable_by_key(|item| item.0);
            items
        }
        _ => revisions(pool, &ids).await?,
    };
    let mut hash = Sha256::new();
    hash.update(FORMAT);
    // An artist record lists its names since this mark. Only artists are read again.
    if kind == "artist" {
        hash.update(b"names 2");
    }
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
        seen,
    });
    if let Err(error) = plan.save().await {
        tracing::warn!(root=%uuid, %error, "could not keep what a document holds");
    }
    let mut plans = plans();
    if plans.len() >= KNOWN {
        // An old one still saves most of the work of its next version.
        let mut ages: Vec<_> = plans.values().map(|p| p.made).collect();
        let (_, middle, _) = ages.select_nth_unstable(KNOWN / 2);
        let middle = *middle;
        plans.retain(|_, p| p.made > middle);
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

/// Whether the document at this address is on disk, so that reading it makes
/// nothing.
pub(crate) async fn made(address: &DocumentAddress) -> bool {
    tokio::fs::try_exists(file(address)).await.unwrap_or(false)
}

/// Whether it is known without asking the database what the document of this
/// record holds. Only large ones are kept in a file.
pub(crate) async fn planned(id: Uuid) -> bool {
    let fresh = |p: &&Arc<Plan>| p.root == id && p.made.elapsed() < KNOWN_FOR;
    let held = plans().values().find(fresh).is_some();
    held || tokio::fs::try_exists(Plan::file(id)).await.unwrap_or(false)
}

/// The compressed document at an address, or nothing when it has another
/// address by now.
pub(crate) async fn open(pool: &PgPool, address: &DocumentAddress) -> Result<Option<Vec<u8>>> {
    type Locks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static BUILDING: LazyLock<Locks> = LazyLock::new(Mutex::default);
    static ROOM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(12);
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
        let (body, faces, read) = build(pool, address, &plan).await?;
        let faces: Vec<u8> = faces
            .into_iter()
            .flat_map(|(id, face)| [&id.into_bytes()[..], &face.to_le_bytes()].concat())
            .collect();
        keep(&path, &body).await?;
        let beside = path.to_string_lossy().replace(".json.gz", FACES);
        tokio::fs::write(beside, faces).await?;
        tracing::info!(
            id=%address.id,
            records = plan.items.len(),
            read,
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

/// The document before this one, and what links showed of its items.
struct Previous {
    text: String,
    faces: Faces,
}

#[derive(Deserialize)]
struct Items<'a> {
    #[serde(borrow)]
    items: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct Head {
    edition: HeadEdition,
}

#[derive(Deserialize)]
struct HeadEdition {
    revision: i64,
    record: HeadRecord,
}

#[derive(Deserialize)]
struct HeadRecord {
    id: Uuid,
}

async fn previous(address: &DocumentAddress) -> Option<Previous> {
    let path = file(address);
    let own = path.file_name()?.to_str()?;
    let same = own.rsplit_once('-')?.0;
    let mut files = tokio::fs::read_dir(path.parent()?).await.ok()?;
    let mut newest = None;
    while let Ok(Some(entry)) = files.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|n| n.ends_with(".json.gz")) else {
            continue;
        };
        if name.rsplit_once('-').is_none_or(|(n, _)| n != same) {
            continue;
        }
        let Some(made) = entry.metadata().await.ok().and_then(|m| m.modified().ok()) else {
            continue;
        };
        if newest.as_ref().is_none_or(|(at, _)| *at < made) {
            newest = Some((made, entry.path()));
        }
    }
    let (_, at) = newest?;
    let body = tokio::fs::read(&at).await.ok()?;
    // Without them it was made by an older version, which can lack fields.
    let beside = at.to_string_lossy().replace(".json.gz", FACES);
    let faces = tokio::fs::read(beside).await.ok()?;
    tokio::task::block_in_place(|| {
        let mut text = String::new();
        GzDecoder::new(&body[..]).read_to_string(&mut text).ok()?;
        let faces = faces
            .as_chunks::<24>()
            .0
            .iter()
            .filter_map(|row| {
                let (id, face) = row.split_at(16);
                Some((
                    Uuid::from_slice(id).ok()?,
                    u64::from_le_bytes(face.try_into().ok()?),
                ))
            })
            .collect();
        Some(Previous { text, faces })
    })
}

/// The IDs that a record's JSON names.
fn mentioned(json: &str) -> impl Iterator<Item = Uuid> {
    json.match_indices('"').filter_map(|(at, _)| {
        let id = json.as_bytes().get(at + 1..at + 38)?;
        (id[8] == b'-' && id[36] == b'"')
            .then(|| Uuid::try_parse_ascii(&id[..36]).ok())
            .flatten()
    })
}

/// Records as a document holds them, in the order asked.
async fn read_records(
    pool: &PgPool,
    ids: &[i32],
    lang: &str,
) -> Result<(Vec<(Uuid, String)>, Faces)> {
    let (records, faces) = read::records_and_faces(pool, ids, lang).await?;
    let made = tokio::task::block_in_place(|| {
        records
            .into_iter()
            .map(|found| {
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
                Ok((bundle.edition.record.id, serde_json::to_string(&bundle)?))
            })
            .collect::<Result<_>>()
    })?;
    Ok((made, faces))
}

/// The same, for any number of records.
fn read_all<'a>(
    pool: &'a PgPool,
    ids: &'a [i32],
    lang: &'a str,
) -> impl futures_util::Stream<Item = Result<(Vec<(Uuid, String)>, Faces)>> + 'a {
    stream::iter(ids.chunks(STEP).map(<[i32]>::to_vec))
        .map(move |step| async move { read_records(pool, &step, lang).await })
        .buffered(STEPS)
}

/// Read only what is new, what changed, and what shows something of these.
/// Everything else is as it was in the document before. Nothing is returned
/// when that would be most of it.
async fn renew(
    pool: &PgPool,
    lang: &str,
    plan: &Plan,
    old: &Previous,
) -> Result<Option<(HashMap<Uuid, String>, Faces, usize)>> {
    let mut before = tokio::task::block_in_place(|| -> Result<_> {
        let mut before = HashMap::new();
        for raw in serde_json::from_str::<Items>(&old.text)?.items {
            let head: Head = serde_json::from_str(raw.get())?;
            before.insert(head.edition.record.id, (head.edition.revision, raw.get()));
        }
        Ok(before)
    })?;
    let most = plan.items.len() / 2;
    let mut kept = HashMap::new();
    let (mut fresh, mut new) = (Vec::new(), HashSet::new());
    for (item, id, revision) in &plan.items {
        match before.remove(id) {
            Some((r, raw)) if r == *revision => {
                kept.insert(*id, (*item, raw));
            }
            Some(_) => fresh.push(*item),
            None => {
                new.insert(*id);
                fresh.push(*item);
            }
        }
    }
    if fresh.len() > most {
        return Ok(None);
    }
    let mut made = HashMap::new();
    let mut faces = old.faces.clone();
    // The root is in most links. Its IDs can grow without a new revision.
    let root = plan.items.iter().find(|item| item.1 == plan.root);
    let looked_at: Vec<i32> = fresh.iter().copied().chain(root.map(|r| r.0)).collect();
    let shown = read::faces(pool, &looked_at, lang).await?;
    let mut steps = std::pin::pin!(read_all(pool, &fresh, lang));
    while let Some((records, seen)) = steps.try_next().await? {
        made.extend(records);
        faces.extend(seen);
    }
    // Links to these show something else now. The rest of `before` is gone.
    let mut moved: HashSet<Uuid> = before.into_keys().collect();
    let lists_differ = !moved.is_empty() || !new.is_empty();
    let again: HashSet<i32> = fresh.iter().copied().collect();
    let root_is_fresh = root.is_some_and(|root| again.contains(&root.0));
    moved.extend(
        shown
            .iter()
            .filter(|(id, face)| match old.faces.get(*id) {
                Some(before) => before != *face,
                None => **id != plan.root || root_is_fresh,
            })
            .map(|(id, _)| *id),
    );
    let stale: Vec<i32> = tokio::task::block_in_place(|| {
        // An album lists a new edition, which only the edition itself names.
        let mut parents: HashSet<Uuid> = made
            .iter()
            .filter(|(id, _)| new.contains(id))
            .flat_map(|(_, json)| mentioned(json))
            .collect();
        if lists_differ {
            parents.insert(plan.root);
        }
        kept.iter()
            .filter(|(id, (_, raw))| {
                parents.contains(id) || mentioned(raw).any(|other| moved.contains(&other))
            })
            .map(|(_, (item, _))| *item)
            .collect()
    });
    if fresh.len() + stale.len() > most {
        return Ok(None);
    }
    faces.extend(shown);
    let mut steps = std::pin::pin!(read_all(pool, &stale, lang));
    while let Some((records, seen)) = steps.try_next().await? {
        made.extend(records);
        faces.extend(seen);
    }
    let read = made.len();
    for (id, (_, raw)) in kept {
        made.entry(id).or_insert_with(|| raw.to_owned());
    }
    Ok(Some((made, faces, read)))
}

/// Where two records differ first.
fn difference(old: &Value, new: &Value, at: &str) -> Option<String> {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => a
            .keys()
            .chain(b.keys().filter(|k| !a.contains_key(*k)))
            .find_map(|k| difference(&old[k], &new[k], &format!("{at}.{k}"))),
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .enumerate()
            .find_map(|(i, (a, b))| difference(a, b, &format!("{at}[{i}]"))),
        _ => (old != new).then(|| {
            let short = |v: &Value| v.to_string().chars().take(60).collect::<String>();
            format!(
                "{} {} -> {}",
                at.trim_start_matches('.'),
                short(old),
                short(new)
            )
        }),
    }
}

/// Read a renewed document whole and compare. Only a mistake in `renew`, or a
/// change that was not marked, makes a difference.
async fn check(pool: PgPool, lang: String, plan: Plan, renewed: HashMap<Uuid, String>) {
    let ids: Vec<i32> = plan.items.iter().map(|item| item.0).collect();
    let held: HashSet<Uuid> = plan.items.iter().map(|item| item.1).collect();
    let mut differ = 0;
    let mut steps = std::pin::pin!(read_all(&pool, &ids, &lang));
    loop {
        let records = match steps.try_next().await {
            Ok(Some((records, _))) => records,
            Ok(None) => break,
            Err(error) => return tracing::warn!(root=%plan.root, %error, "could not check"),
        };
        tokio::task::block_in_place(|| {
            for (id, now) in records {
                let parse = |json: &str| {
                    let mut record: Value = serde_json::from_str(json).unwrap_or_default();
                    // Whoever is not in the document has a record that tells
                    // of its own changes.
                    for link in record["links"].as_array_mut().into_iter().flatten() {
                        let to = link["entity_id"].as_str().and_then(|id| id.parse().ok());
                        if to.is_none_or(|id: Uuid| !held.contains(&id)) {
                            for field in [
                                "external_ids",
                                "image",
                                "image_source",
                                "image_likes",
                                "date",
                            ] {
                                link[field] = Value::Null;
                            }
                        }
                    }
                    // Links in the same position can come in any order.
                    if let Some(links) = record["links"].as_array_mut() {
                        links.sort_by_cached_key(|link| {
                            [
                                "relation",
                                "entity_id",
                                "position",
                                "role",
                                "character",
                                "title",
                            ]
                            .map(|key| link[key].to_string())
                        });
                    }
                    record
                };
                let old = renewed.get(&id).map(|json| parse(json)).unwrap_or_default();
                let now = parse(&now);
                // It changed again since.
                if old["edition"]["revision"] != now["edition"]["revision"] {
                    continue;
                }
                if let Some(field) = difference(&old, &now, "") {
                    differ += 1;
                    if differ <= 3 {
                        tracing::warn!(root=%plan.root, %id, field, "a renewed record is not up to date");
                    }
                }
            }
        });
    }
    tracing::info!(root=%plan.root, records = ids.len(), differ, "checked a renewed document");
}

/// The compressed document, what its links show, and how many records were read.
async fn build(
    pool: &PgPool,
    address: &DocumentAddress,
    plan: &Plan,
) -> Result<(Vec<u8>, Faces, usize)> {
    let lang = &address.language;
    let mut out = GzEncoder::new(Vec::new(), Compression::new(6));
    write!(
        out,
        "{{\"id\":\"{}\",\"language\":{},\"version\":\"{}\",\"items\":[",
        address.id,
        serde_json::to_string(lang)?,
        address.version
    )?;
    let mut first = true;
    let mut write = |out: &mut GzEncoder<Vec<u8>>, json: &str| -> std::io::Result<()> {
        if !std::mem::take(&mut first) {
            out.write_all(b",")?;
        }
        out.write_all(json.as_bytes())
    };
    let renewed = match previous(address).await {
        Some(old) => renew(pool, lang, plan, &old).await?,
        None => None,
    };
    let mut read = plan.items.len();
    let mut faces = if let Some((records, faces, count)) = renewed {
        read = count;
        tokio::task::block_in_place(|| {
            plan.items
                .iter()
                .filter_map(|(_, id, _)| records.get(id))
                .try_for_each(|json| write(&mut out, json))
        })?;
        static RENEWED: AtomicUsize = AtomicUsize::new(0);
        if RENEWED
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(CHECK_EVERY)
        {
            tokio::spawn(check(pool.clone(), lang.clone(), plan.clone(), records));
        }
        faces
    } else {
        let ids: Vec<i32> = plan.items.iter().map(|item| item.0).collect();
        let mut faces = Faces::new();
        let mut steps = std::pin::pin!(read_all(pool, &ids, lang));
        while let Some((records, seen)) = steps.try_next().await? {
            faces.extend(seen);
            tokio::task::block_in_place(|| {
                records
                    .iter()
                    .try_for_each(|(_, json)| write(&mut out, json))
            })?;
        }
        faces
    };
    let held: HashSet<Uuid> = plan.items.iter().map(|item| item.1).collect();
    faces.retain(|id, _| held.contains(id));
    out.write_all(b"]}")?;
    Ok((out.finish()?, faces, read))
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
