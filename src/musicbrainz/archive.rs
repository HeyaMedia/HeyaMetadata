//! Stream verified archives into the chosen destination with bounded backpressure.
//! The JSON schema marker normally follows the last row in the tar stream.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use super::stream::{Encoder, Rows, Seen};
use crate::archive::{ClickHouse, transient};
use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use flate2::{Compression, write::GzEncoder};
use liblzma::{read::XzDecoder, stream::Stream};
use sqlx::PgConnection;
use tokio::{sync::mpsc, task::JoinSet};
use uuid::Uuid;

const BUFFER: usize = 1 << 20;
const ROW_LIMIT: usize = 64 * BUFFER;
const BATCH_SIZE: usize = 4 * BUFFER;
const INSERT_SIZE: usize = 48 * BUFFER;
const ATTEMPTS: u32 = 8;
// Large box sets include all discs, tracks and recording credits on one line.
// Only direct ClickHouse releases need this allowance.
pub(super) fn clickhouse_row_limit(kind: &str) -> usize {
    if kind == "release" {
        256 * BUFFER
    } else {
        ROW_LIMIT
    }
}

// Several rows of the release archive. Raw lines for ClickHouse, or framed
// rows for PostgreSQL.
struct Chunk {
    data: Vec<u8>,
    sequence: i64,
}

fn send(tx: &mpsc::Sender<Chunk>, data: Vec<u8>, sequence: i64) -> Result<()> {
    tx.blocking_send(Chunk { data, sequence })
        .map_err(|_| anyhow::anyhow!("import stopped"))
}

const TABLES: [&str; 3] = ["heya_mb_item", "heya_mb_track", "heya_mb_link"];

struct Packed {
    table: usize,
    gzip: Bytes,
}

fn pack(tx: &mpsc::Sender<Packed>, table: usize, rows: &mut Vec<u8>) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut gzip = GzEncoder::new(Vec::with_capacity(rows.len() / 6), Compression::fast());
    gzip.write_all(rows)?;
    rows.clear();
    tx.blocking_send(Packed {
        table,
        gzip: gzip.finish()?.into(),
    })
    .map_err(|_| anyhow::anyhow!("import stopped"))
}

/// Unpack on one thread, build rows on the others, and keep a few inserts in
/// flight. Every queue is short, so memory stays bounded.
pub(super) async fn stream(
    batch: Uuid,
    path: &Path,
    kind: &str,
    seen: &Arc<Seen>,
) -> Result<(i64, [u64; 3])> {
    let (raw, lines) = mpsc::channel::<Chunk>(8);
    let (out, mut packed) = mpsc::channel::<Packed>(4);
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, raw, true));
    let lines = Arc::new(Mutex::new(lines));
    let cores = std::thread::available_parallelism().map_or(4, usize::from);
    let mut workers = JoinSet::new();
    for _ in 0..cores.saturating_sub(2).clamp(1, 10) {
        let (lines, out, seen, kind) = (lines.clone(), out.clone(), seen.clone(), kind.to_owned());
        workers.spawn_blocking(move || -> Result<[u64; 3]> {
            let mut rows = Rows::default();
            loop {
                let chunk = lines.lock().unwrap().blocking_recv();
                let Some(chunk) = chunk else { break };
                let encoder = Encoder {
                    batch,
                    sequence: chunk.sequence,
                    seen: &seen,
                };
                for line in chunk.data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                    if let Err(error) = encoder.encode(&mut rows, &kind, line) {
                        lines.lock().unwrap().close();
                        let start = String::from_utf8_lossy(&line[..line.len().min(120)]);
                        return Err(error.context(format!("read {kind} {start}")));
                    }
                }
                for (table, rows) in [&mut rows.items, &mut rows.tracks, &mut rows.links]
                    .into_iter()
                    .enumerate()
                {
                    if rows.len() >= INSERT_SIZE {
                        pack(&out, table, rows)?;
                    }
                }
            }
            pack(&out, 0, &mut rows.items)?;
            pack(&out, 1, &mut rows.tracks)?;
            pack(&out, 2, &mut rows.links)?;
            Ok(rows.counts)
        });
    }
    drop(out);
    let mut writes = JoinSet::new();
    let (mut sent, mut next) = (0, 256 * BUFFER);
    let started = std::time::Instant::now();
    while let Some(chunk) = packed.recv().await {
        while writes.len() >= 6 {
            writes.join_next().await.context("write")???;
        }
        sent += chunk.gzip.len();
        writes.spawn(async move { write(TABLES[chunk.table], chunk.gzip).await });
        if sent >= next {
            eprintln!(
                "{kind} · {} MiB sent in {} s",
                sent / BUFFER,
                started.elapsed().as_secs()
            );
            next = sent + 256 * BUFFER;
        }
    }
    while let Some(done) = writes.join_next().await {
        done??;
    }
    let mut counts = [0; 3];
    while let Some(done) = workers.join_next().await {
        for (total, n) in counts.iter_mut().zip(done??) {
            *total += n;
        }
    }
    let (sequence, rows) = reader.await??;
    ensure!(rows > 0, "empty {kind} archive");
    eprintln!(
        "{kind} · {rows} documents, {} items, {} tracks, {} links at {sequence}",
        counts[0], counts[1], counts[2]
    );
    Ok((sequence, counts))
}

async fn write(table: &str, gzip: Bytes) -> Result<()> {
    let db = ClickHouse::connect()?;
    let token = Uuid::new_v4().to_string();
    for attempt in 1..=ATTEMPTS {
        match db.insert(table, &token, gzip.clone()).await {
            Ok(()) => return Ok(()),
            Err(error) if transient(&error) && attempt < ATTEMPTS => {
                eprintln!("{table} · {error}, trying again ({attempt}/{ATTEMPTS})");
                tokio::time::sleep(delay(attempt)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the last attempt returns")
}

/// The first documents of an archive. The rest is not unpacked.
pub(super) async fn sample(path: &Path, kind: &str, records: usize) -> Result<(i64, Vec<Vec<u8>>)> {
    let (raw, mut chunks) = mpsc::channel::<Chunk>(2);
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, raw, true));
    let (mut lines, mut sequence) = (Vec::new(), 0);
    while lines.len() < records
        && let Some(chunk) = chunks.recv().await
    {
        sequence = chunk.sequence;
        lines.extend(
            chunk
                .data
                .split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(<[u8]>::to_vec),
        );
    }
    drop(chunks);
    let _ = reader.await?;
    ensure!(!lines.is_empty(), "no {kind} documents");
    lines.truncate(records);
    Ok((sequence, lines))
}

pub(super) async fn write_lines(
    batch: Uuid,
    sequence: i64,
    kind: &str,
    lines: &[Vec<u8>],
    seen: &Seen,
) -> Result<()> {
    let mut rows = Rows::default();
    let encoder = Encoder {
        batch,
        sequence,
        seen,
    };
    for line in lines {
        encoder.encode(&mut rows, kind, line)?;
    }
    for (table, rows) in TABLES.iter().zip([rows.items, rows.tracks, rows.links]) {
        if !rows.is_empty() {
            let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
            gzip.write_all(&rows)?;
            write(table, gzip.finish()?.into()).await?;
        }
    }
    Ok(())
}

fn delay(attempt: u32) -> Duration {
    Duration::from_secs((1 << attempt).min(60))
}

pub(super) async fn stage(conn: &mut PgConnection, path: &Path, kind: &str) -> Result<i64> {
    let (tx, mut rx) = mpsc::channel::<Chunk>(2);
    let mut copy = conn
        .copy_in_raw("COPY pg_temp.mb_stage(kind,raw_bytes,body) FROM STDIN (FORMAT BINARY)")
        .await?;
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, tx, false));
    while let Some(chunk) = rx.recv().await {
        copy.send(chunk.data).await?;
    }
    let sequence = match reader.await? {
        Ok((seq, _)) => seq,
        Err(error) => {
            copy.abort("invalid MusicBrainz archive").await?;
            return Err(error);
        }
    };
    let rows = copy.finish().await?;
    ensure!(rows > 0, "empty {kind} archive");
    eprintln!("{kind} · {rows} rows at {sequence}");
    Ok(sequence)
}

fn number(mut entry: impl Read, current: &mut Option<i64>) -> Result<()> {
    ensure!(current.is_none(), "duplicate archive marker");
    let mut text = String::new();
    entry.by_ref().take(65).read_to_string(&mut text)?;
    ensure!(text.len() <= 64, "invalid archive marker");
    *current = Some(text.trim().parse()?);
    Ok(())
}

fn decode(file: File, kind: &str, tx: mpsc::Sender<Chunk>, columnar: bool) -> Result<(i64, u64)> {
    let length = file.metadata()?.len();
    let decoder = XzDecoder::new_stream(file, Stream::new_stream_decoder(128 << 20, 0)?);
    let mut tar = tar::Archive::new(decoder);
    let member = format!("mbdump/{kind}");
    let (mut sequence, mut schema, mut json) = (None, None, None);
    let mut seen = false;
    let mut count = 0;
    for entry in tar.entries()? {
        let entry = entry?;
        ensure!(
            entry.header().entry_type().is_file(),
            "unexpected tar member type"
        );
        match entry.path()?.to_str().context("non-UTF8 member name")? {
            "REPLICATION_SEQUENCE" => number(entry, &mut sequence)?,
            "SCHEMA_SEQUENCE" => number(entry, &mut schema)?,
            "JSON_DUMPS_SCHEMA_NUMBER" => number(entry, &mut json)?,
            "TIMESTAMP" | "README" | "COPYING" => (),
            name if name == member && !seen => {
                seen = true;
                let sequence = if columnar {
                    sequence
                        .filter(|&s| s > 0)
                        .context("missing replication sequence before data")?
                } else {
                    0
                };
                count = records(entry, kind, &tx, columnar, sequence)?;
            }
            name => bail!("unexpected or duplicate archive member {name}"),
        }
    }
    // tar stops on its end marker. Check the XZ footer and reject trailing streams too.
    let mut decoder = tar.into_inner();
    let mut tail = Vec::new();
    Read::by_ref(&mut decoder)
        .take(1 << 20)
        .read_to_end(&mut tail)?;
    ensure!(
        tail.len() < 1 << 20 && tail.iter().all(|&b| b == 0) && decoder.total_in() == length,
        "trailing archive data"
    );
    ensure!(seen, "missing {member}");
    ensure!(
        schema == Some(31) && json == Some(1),
        "unsupported dump schema {schema:?}/{json:?}"
    );
    Ok((
        sequence
            .filter(|&s| s > 0)
            .context("invalid replication sequence")?,
        count,
    ))
}

// PostgreSQL binary COPY framing avoids reparsing backslashes, tabs or
// quotes in JSON. A jsonb wire value is a version byte followed by JSON.
fn records(
    input: impl Read,
    kind: &str,
    tx: &mpsc::Sender<Chunk>,
    columnar: bool,
    sequence: i64,
) -> Result<u64> {
    let mut input = BufReader::with_capacity(128 << 10, input);
    let capacity = if columnar { BATCH_SIZE } else { BUFFER };
    let limit = if columnar {
        clickhouse_row_limit(kind)
    } else {
        ROW_LIMIT
    };
    let mut count = 0;
    let mut bytes = Vec::with_capacity(capacity);
    if !columnar {
        bytes.extend_from_slice(b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0");
    }
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = (&mut input)
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        count += 1;
        ensure!(
            line.len() <= limit,
            "{kind} row {count} exceeds {} MiB",
            limit / BUFFER
        );
        ensure!(!line.is_empty(), "blank {kind} row {count}");
        if columnar {
            bytes.extend_from_slice(&line);
            bytes.push(b'\n');
        } else {
            bytes.extend_from_slice(&3_i16.to_be_bytes());
            bytes.extend_from_slice(&(kind.len() as i32).to_be_bytes());
            bytes.extend_from_slice(kind.as_bytes());
            bytes.extend_from_slice(&4_i32.to_be_bytes());
            bytes.extend_from_slice(&(line.len() as i32).to_be_bytes());
            bytes.extend_from_slice(&(line.len() as i32 + 1).to_be_bytes());
            bytes.push(1);
            bytes.extend_from_slice(&line);
        }
        if bytes.len() >= capacity {
            send(tx, bytes, sequence)?;
            bytes = Vec::with_capacity(capacity);
        }
    }
    if !columnar {
        bytes.extend_from_slice(&(-1_i16).to_be_bytes());
    }
    if !bytes.is_empty() {
        send(tx, bytes, sequence)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_releases_have_the_larger_limit() {
        for kind in crate::musicbrainz::TYPES {
            let expected = if *kind == "release" { 256 } else { 64 };
            assert_eq!(clickhouse_row_limit(kind), expected * BUFFER);
        }
    }
}
