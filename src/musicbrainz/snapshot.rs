//! Compare a full signed export with the tables, page by page. Only what
//! differs is written, and records that the export no longer has are removed
//! after all of it was read. Into empty tables this loads the whole export.
//! It goes through the same code as the hourly packets, so a full load is
//! slow.
//!
//! A record differs when the hash of its document does.
//!
//! The export names no merged IDs, so there are no redirects to keep.
use super::{
    TYPES, archive, kinds as names,
    source::Source,
    store,
    stream::Rows,
    update,
    write::{self, Writer},
};
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection};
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
    src: &Source,
    types: Option<&str>,
    allow_removals: bool,
) -> Result<()> {
    store::lock(conn).await?;
    let oldest = update::state(conn).await?.map_or(0, |s| s.snapshot);
    let kinds = super::selection(types)?;
    let mut writer = Writer::load(conn).await?;
    let inventory = src.inventory().await?;
    let mut seen = Seen::default();
    let mut sequence = None;
    for &kind in &kinds {
        eprintln!("Verifying {kind} archive");
        let path = src.snapshot(&inventory, kind).await?;
        let n = compare(conn, &mut writer, &path, kind, oldest, &mut seen)
            .await
            .with_context(|| format!("reconcile {kind}"))?;
        tokio::fs::remove_file(path).await?;
        ensure!(
            sequence.replace(n).is_none_or(|s| s == n),
            "mixed snapshot sequences"
        );
    }
    let n = sequence.context("empty snapshot")?;
    remove(conn, &kinds, n, &seen, allow_removals).await?;

    let mut tx = conn.begin().await?;
    sqlx::query(
        "INSERT INTO musicbrainz_updates(sequence,snapshot) VALUES ($1,true)
         ON CONFLICT (sequence) DO UPDATE SET snapshot=true,applied_at=now()",
    )
    .bind(i32::try_from(n)?)
    .execute(&mut *tx)
    .await?;
    // The export covers what hourly files lacked until then.
    sqlx::query(
        "UPDATE musicbrainz_updates SET missing_kinds=nullif(ARRAY(
             SELECT unnest(missing_kinds) EXCEPT SELECT unnest($2::text[])),'{}')
         WHERE sequence<=$1 AND missing_kinds IS NOT NULL",
    )
    .bind(i32::try_from(n)?)
    .bind(&kinds)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Compare one archive, and return the packet it belongs to.
async fn compare(
    conn: &mut PgConnection,
    writer: &mut Writer,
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
                written +=
                    write_page(conn, writer, kind, n, std::mem::take(&mut page), seen).await?;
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
        written += write_page(conn, writer, kind, n, page, seen).await?;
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
async fn write_page(
    conn: &mut PgConnection,
    writer: &mut Writer,
    kind: &str,
    n: i64,
    lines: Vec<Vec<u8>>,
    seen: &mut Seen,
) -> Result<usize> {
    let documents = parse(kind, lines).await?;
    let mbids: Vec<Uuid> = documents.iter().map(|d| d.mbid).collect();
    type Held = (Uuid, i32, i32, Option<i64>);
    let held: HashMap<Uuid, Held> = sqlx::query_as::<_, Held>(
        "SELECT i.uuid,i.id,r.sequence,r.checksum FROM unnest($1::uuid[]) w(mbid)
         JOIN items i ON i.uuid=w.mbid AND i.kind=$2::item_kind
         JOIN musicbrainz_records r ON r.item_id=i.id",
    )
    .bind(&mbids)
    .bind(names::item_kind(kind))
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| (row.0, row))
    .collect();
    let mut rows = Rows::default();
    let mut hashes = HashMap::new();
    for mut document in documents {
        if let Some(&(_, id, sequence, hash)) = held.get(&document.mbid) {
            seen.add(id);
            // An hourly packet newer than the export wins.
            if i64::from(sequence) > n || hash == Some(document.hash) {
                continue;
            }
        }
        hashes.insert((kind, document.mbid), document.hash);
        rows.items.append(&mut document.rows.items);
        rows.tracks.append(&mut document.rows.tracks);
        rows.links.append(&mut document.rows.links);
    }
    if rows.items.is_empty() {
        return Ok(0);
    }
    let count = writer.apply(conn, n, rows, &hashes, None).await?;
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
    kinds: &[&str],
    n: i64,
    seen: &Seen,
    allow: bool,
) -> Result<()> {
    let mut wanted: HashMap<&str, (usize, Vec<i32>)> = TYPES
        .iter()
        .filter(|k| kinds.contains(k))
        .map(|&k| (k, (0, Vec::new())))
        .collect();
    let mut last = 0;
    loop {
        let rows: Vec<(i32, String, i32)> = sqlx::query_as(
            "SELECT r.item_id,i.kind::text,r.sequence FROM musicbrainz_records r
             JOIN items i ON i.id=r.item_id
             WHERE r.item_id>$1 ORDER BY r.item_id LIMIT 200000",
        )
        .bind(last)
        .fetch_all(&mut *conn)
        .await?;
        let Some(end) = rows.last() else { break };
        last = end.0;
        for (id, kind, sequence) in rows {
            if let Some((held, gone)) = names::of_item(&kind).and_then(|k| wanted.get_mut(k)) {
                *held += 1;
                if i64::from(sequence) <= n && !seen.has(id) {
                    gone.push(id);
                }
            }
        }
    }
    let too_many: Vec<String> = wanted
        .iter()
        .filter(|(_, (held, gone))| gone.len() * 100 > *held)
        .map(|(kind, (held, gone))| format!("{kind} {} of {held}", gone.len()))
        .collect();
    ensure!(
        allow || too_many.is_empty(),
        "the export lacks more than one percent: {}. Nothing was removed; \
         use --allow-removals if that is right",
        too_many.join(", ")
    );
    for (kind, (_, gone)) in wanted {
        for part in gone.chunks(REMOVALS) {
            write::remove(conn, part).await?;
        }
        if !gone.is_empty() {
            eprintln!("{kind} · {} removed", gone.len());
        }
    }
    Ok(())
}
