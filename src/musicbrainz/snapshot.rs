//! Compare a full signed export with the `mb` tables, page by page. Only what
//! differs is written, and records that the export no longer has are removed
//! after all of it was read.
//!
//! A record differs when the hash of its document does. Records from the load
//! have no hash yet: for those the size of the source document is compared,
//! and the hash of an equal one is kept from then on.
//!
//! The export names no merged IDs, so there are no redirects to keep.
use super::{
    archive,
    load::Known,
    pg::{KINDS, kind_id},
    search,
    source::Source,
    store,
    stream::Rows,
    update,
};
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection, PgPool};
use std::{collections::HashMap, path::Path, time::Instant};
use uuid::Uuid;

/// Documents compared with one statement, and the text they may add up to.
const PAGE: usize = 5_000;
const PAGE_BYTES: usize = 64 << 20;
/// Records removed in one transaction.
const REMOVALS: usize = 2_000;

/// Record numbers that the export has.
#[derive(Default)]
struct Seen(Vec<u64>);

impl Seen {
    fn add(&mut self, id: i32) {
        let id = id as usize;
        if id / 64 >= self.0.len() {
            self.0.resize(id / 64 + 1, 0);
        }
        self.0[id / 64] |= 1 << (id % 64);
    }

    fn has(&self, id: i32) -> bool {
        let id = id as usize;
        self.0
            .get(id / 64)
            .is_some_and(|word| word & (1 << (id % 64)) != 0)
    }
}

pub(super) async fn run(
    conn: &mut PgConnection,
    pool: &PgPool,
    src: &Source,
    types: Option<&str>,
    allow_removals: bool,
) -> Result<()> {
    store::lock(conn).await?;
    let state = update::state(conn).await?;
    let held = store::Checkpoint {
        kinds: state.kinds.clone(),
        snapshot: state.snapshot,
        sequence: state.sequence,
    };
    let mut kinds = super::selection(types, Some(&held))?;
    // Recordings before releases, which carry shorter copies of them.
    kinds.sort();
    let mut known = update::prepare(conn).await?;
    let inventory = src.inventory().await?;
    let mut seen = Seen::default();
    let mut sequence = None;
    for kind in &kinds {
        eprintln!("Verifying {kind} archive");
        let path = src.snapshot(&inventory, kind).await?;
        let n = compare(conn, &mut known, &path, kind, state.snapshot, &mut seen)
            .await
            .with_context(|| format!("reconcile {kind}"))?;
        tokio::fs::remove_file(path).await?;
        ensure!(
            sequence.replace(n).is_none_or(|s| s == n),
            "mixed snapshot sequences"
        );
    }
    let n = sequence.context("empty snapshot")?;
    ensure!(
        n >= state.sequence || kinds.iter().all(|k| state.kinds.contains(k)),
        "sync until the export covers the checkpoint before adding types"
    );
    remove(conn, &kinds, n, &seen, allow_removals).await?;

    let mut tx = conn.begin().await?;
    sqlx::query(
        "INSERT INTO mb.update(sequence,snapshot,kinds) VALUES ($1,true,$2)
         ON CONFLICT (sequence) DO UPDATE SET snapshot=true,applied_at=now()",
    )
    .bind(i32::try_from(n)?)
    .bind(&kinds)
    .execute(&mut *tx)
    .await?;
    // The export covers what hourly files lacked until then.
    sqlx::query("UPDATE mb.update SET missing=NULL WHERE sequence<=$1")
        .bind(i32::try_from(n)?)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE mb.update SET kinds=$1 WHERE sequence=(SELECT max(sequence) FROM mb.update)",
    )
    .bind(&kinds)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    search::refresh_ranking(pool, false).await
}

/// Compare one archive, and return the packet it belongs to.
async fn compare(
    conn: &mut PgConnection,
    known: &mut Known,
    path: &Path,
    kind: &str,
    oldest: i64,
    seen: &mut Seen,
) -> Result<i64> {
    let started = Instant::now();
    let (mut chunks, reader) = archive::open(path, kind)?;
    let (mut page, mut bytes) = (Vec::new(), 0);
    let (mut read, mut written, mut shown) = (0, 0, Instant::now());
    while let Some(chunk) = chunks.recv().await {
        let n = chunk.sequence;
        ensure!(n >= oldest, "older than the last inventory");
        for line in chunk.data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            bytes += line.len();
            page.push(line.to_vec());
            if page.len() >= PAGE || bytes >= PAGE_BYTES {
                read += page.len();
                written += write(conn, known, kind, n, std::mem::take(&mut page), seen).await?;
                bytes = 0;
            }
        }
        if shown.elapsed().as_secs() >= 20 {
            shown = Instant::now();
            eprintln!("{kind} · {read} read · {written} written");
        }
    }
    let (n, documents) = reader.await??;
    ensure!(documents > 0, "empty {kind} archive");
    if !page.is_empty() {
        written += write(conn, known, kind, n, page, seen).await?;
    }
    eprintln!(
        "{kind} · {documents} read · {written} written · {:.0} s",
        started.elapsed().as_secs_f64()
    );
    Ok(n)
}

struct Document {
    mbid: Uuid,
    bytes: usize,
    hash: i64,
    rows: Rows,
}

/// Parse a page on several threads, which is most of the work.
async fn parse(kind: &str, mut lines: Vec<Vec<u8>>) -> Result<Vec<Document>> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let each = lines.len().div_ceil(threads).max(1);
    let mut tasks = Vec::new();
    while !lines.is_empty() {
        let part: Vec<_> = lines.drain(..each.min(lines.len())).collect();
        let kind = kind.to_owned();
        tasks.push(tokio::task::spawn_blocking(move || {
            part.iter()
                .map(|line| {
                    let mut rows = Rows::default();
                    let (mbid, hash) = archive::document(&kind, line, &mut rows)?;
                    Ok(Document {
                        mbid,
                        bytes: line.len(),
                        hash,
                        rows,
                    })
                })
                .collect::<Result<Vec<_>>>()
        }));
    }
    let mut documents = Vec::new();
    for task in tasks {
        documents.extend(task.await??);
    }
    Ok(documents)
}

/// Write the documents of one page that differ from what is held. Returns how
/// many records were written.
async fn write(
    conn: &mut PgConnection,
    known: &mut Known,
    kind: &str,
    n: i64,
    lines: Vec<Vec<u8>>,
    seen: &mut Seen,
) -> Result<usize> {
    let documents = parse(kind, lines).await?;
    let number = kind_id(kind)?;
    let mbids: Vec<Uuid> = documents.iter().map(|d| d.mbid).collect();
    type Held = (Uuid, i32, Option<i32>, Option<i32>, Option<i64>);
    let held: HashMap<Uuid, Held> = sqlx::query_as::<_, Held>(
        "SELECT i.mbid,i.id,i.sequence,i.raw_bytes,h.hash FROM unnest($1::uuid[]) r(mbid)
         JOIN mb.item i ON i.mbid=r.mbid AND i.kind=$2
         LEFT JOIN mb.item_hash h ON h.item=i.id",
    )
    .bind(&mbids)
    .bind(number)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| (row.0, row))
    .collect();
    let mut rows = Rows::default();
    let mut hashes = HashMap::new();
    let (mut unhashed, mut values) = (Vec::new(), Vec::new());
    for mut document in documents {
        if let Some(&(_, id, sequence, size, hash)) = held.get(&document.mbid) {
            seen.add(id);
            if let Some(sequence) = sequence {
                // An hourly packet newer than the export wins.
                if i64::from(sequence) > n || hash == Some(document.hash) {
                    continue;
                }
                let size = size.and_then(|s| usize::try_from(s).ok());
                if hash.is_none() && size == Some(document.bytes) {
                    unhashed.push(id);
                    values.push(document.hash);
                    continue;
                }
            }
        }
        hashes.insert((number, document.mbid), document.hash);
        rows.items.append(&mut document.rows.items);
        rows.tracks.append(&mut document.rows.tracks);
        rows.links.append(&mut document.rows.links);
    }
    if !unhashed.is_empty() {
        sqlx::query(
            "INSERT INTO mb.item_hash(item,hash) SELECT * FROM unnest($1::int4[],$2::int8[])
             ON CONFLICT (item) DO NOTHING",
        )
        .bind(&unhashed)
        .bind(&values)
        .execute(&mut *conn)
        .await?;
    }
    if rows.items.is_empty() {
        return Ok(0);
    }
    let count = update::apply(conn, known, n, rows, &hashes, None).await?;
    for &id in &count.ids {
        seen.add(id);
    }
    Ok(count.records)
}

/// Remove the records of `kinds` that the export does not have and that no
/// newer packet has written. Nothing is removed when too many of one kind are
/// gone, unless allowed.
async fn remove(
    conn: &mut PgConnection,
    kinds: &[String],
    n: i64,
    seen: &Seen,
    allow: bool,
) -> Result<()> {
    let mut wanted = HashMap::new();
    for kind in kinds {
        wanted.insert(kind_id(kind)?, (0_usize, Vec::new()));
    }
    let mut last = 0;
    loop {
        let rows: Vec<(i32, i16, i32)> = sqlx::query_as(
            "SELECT id,kind,sequence FROM mb.item WHERE id>$1 AND sequence IS NOT NULL
             ORDER BY id LIMIT 200000",
        )
        .bind(last)
        .fetch_all(&mut *conn)
        .await?;
        let Some(end) = rows.last() else { break };
        last = end.0;
        for (id, kind, sequence) in rows {
            if let Some((held, gone)) = wanted.get_mut(&kind) {
                *held += 1;
                if i64::from(sequence) <= n && !seen.has(id) {
                    gone.push(id);
                }
            }
        }
    }
    let name = |kind: i16| {
        usize::try_from(kind)
            .ok()
            .and_then(|k| KINDS.get(k))
            .copied()
            .unwrap_or_default()
    };
    let too_many: Vec<String> = wanted
        .iter()
        .filter(|(_, (held, gone))| gone.len() * 100 > *held)
        .map(|(&kind, (held, gone))| format!("{} {} of {held}", name(kind), gone.len()))
        .collect();
    ensure!(
        allow || too_many.is_empty(),
        "the export lacks more than one percent: {}. Nothing was removed; \
         use --allow-removals if that is right",
        too_many.join(", ")
    );
    for (kind, (_, gone)) in wanted {
        for part in gone.chunks(REMOVALS) {
            update::remove(conn, part, n).await?;
        }
        if !gone.is_empty() {
            eprintln!("{} · {} removed", name(kind), gone.len());
        }
    }
    Ok(())
}
