//! Stream verified archives into the chosen destination with bounded backpressure.
//! The JSON schema marker normally follows the last row in the tar stream.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Duration,
};

use crate::archive::{ClickHouse, transient};
use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use liblzma::{read::XzDecoder, stream::Stream};
use sqlx::PgConnection;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const BUFFER: usize = 1 << 20;
const ROW_LIMIT: usize = 64 * BUFFER;
const BATCH_SIZE: usize = 16 * BUFFER;
const ATTEMPTS: u32 = 8;
// Keep each receipt query below ClickHouse's default 256 KiB query size.
const RECEIPT_IDS: usize = 2048;
// Large box sets include all discs, tracks and recording credits on one line.
// Only direct ClickHouse releases need this allowance.
pub(super) fn clickhouse_row_limit(kind: &str) -> usize {
    if kind == "release" {
        256 * BUFFER
    } else {
        ROW_LIMIT
    }
}

struct Chunk {
    data: Vec<u8>,
    // Let ordinary batches overlap I/O. For an outlier, wait until the
    // database accepts it before allocating buffers for the next row.
    written: Option<oneshot::Sender<()>>,
}

fn send(tx: &mpsc::Sender<Chunk>, data: Vec<u8>, wait: bool) -> Result<()> {
    let (written, receipt) = if wait {
        let (sender, receiver) = oneshot::channel();
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    tx.blocking_send(Chunk { data, written })
        .map_err(|_| anyhow::anyhow!("import stopped"))?;
    if let Some(receipt) = receipt {
        receipt
            .blocking_recv()
            .context("large row write interrupted")?;
    }
    Ok(())
}

pub(super) async fn stream(
    db: &ClickHouse,
    batch: Uuid,
    path: &Path,
    kind: &str,
) -> Result<(i64, u64)> {
    let (tx, mut rx) = mpsc::channel::<Chunk>(2);
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, tx, Some(batch)));
    let mut bytes = 0;
    let mut next = 256 * BUFFER;
    while let Some(Chunk { data, written }) = rx.recv().await {
        bytes += data.len();
        insert(db, batch, kind, Bytes::from(data)).await?;
        if let Some(done) = written {
            let _ = done.send(());
        }
        if bytes >= next {
            eprintln!("{kind} · {} MiB streamed", bytes / BUFFER);
            next = bytes + 256 * BUFFER;
        }
    }
    let (seq, rows) = reader.await??;
    ensure!(rows > 0, "empty {kind} archive");
    eprintln!("{kind} · {rows} rows at {seq}");
    Ok((seq, rows))
}

// A transport error can arrive after ClickHouse committed the insert, or
// while it still runs. Replay a chunk of the unpublished batch only after a
// receipt shows that none of its rows exist.
async fn insert(db: &ClickHouse, batch: Uuid, kind: &str, data: Bytes) -> Result<()> {
    let tag = format!("heya-chunk-{}", Uuid::new_v4());
    let sql = format!("INSERT INTO heya_musicbrainz /* {tag} */ FORMAT JSONEachRow");
    let mut unknown = None;
    for attempt in 1..=ATTEMPTS {
        if let Some(error) = unknown.take() {
            eprintln!("{kind} · {error}, checking write ({attempt}/{ATTEMPTS})");
            tokio::time::sleep(delay(attempt)).await;
            match receipt(db, batch, kind, &tag, &data).await {
                Ok(Some(true)) => return Ok(()),
                Ok(Some(false)) => (),
                Ok(None) => {
                    unknown = Some(error);
                    continue;
                }
                Err(error) if transient(&error) => {
                    unknown = Some(error);
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        match db.execute_bytes(&sql, data.clone()).await {
            Ok(()) => return Ok(()),
            Err(error) if transient(&error) => unknown = Some(error),
            Err(error) => return Err(error),
        }
    }
    let error = unknown.unwrap_or_else(|| anyhow::anyhow!("ClickHouse unavailable"));
    Err(error.context(format!(
        "{kind} write outcome unknown after {ATTEMPTS} attempts"
    )))
}

fn delay(attempt: u32) -> Duration {
    Duration::from_secs((1 << attempt).min(60))
}

#[derive(serde::Deserialize)]
struct Row {
    mbid: Uuid,
}

fn mbids(data: &[u8]) -> Result<Vec<Uuid>> {
    serde_json::Deserializer::from_slice(data)
        .into_iter::<Row>()
        .map(|row| Ok(row?.mbid))
        .collect()
}

// None while an attempt still runs. Otherwise, whether every row of the chunk
// exists exactly once in this batch.
async fn receipt(
    db: &ClickHouse,
    batch: Uuid,
    kind: &str,
    tag: &str,
    data: &[u8],
) -> Result<Option<bool>> {
    let running = db
        .query(
            "SELECT count() FROM system.processes
            WHERE query_id!=queryID() AND position(query,{tag:String})>0 FORMAT TabSeparated",
            &[("tag", tag)],
            vec![],
        )
        .await?;
    if running.trim() != "0" {
        return Ok(None);
    }
    let mut ids = mbids(data)?;
    let rows = ids.len() as u64;
    ids.sort_unstable();
    ids.dedup();
    let batch = batch.to_string();
    let (mut found, mut unique) = (0, 0);
    for group in ids.chunks(RECEIPT_IDS) {
        let text = db
            .query(
                &format!(
                    "SELECT count(),uniqExact(mbid) FROM heya_musicbrainz
                    WHERE kind={{kind:String}} AND batch={{batch:UUID}} AND mbid IN ({})
                    FORMAT TabSeparated",
                    super::columnar::ids(group.iter().copied())
                ),
                &[("kind", kind), ("batch", &batch)],
                vec![],
            )
            .await?;
        let (n, u) = text
            .trim()
            .split_once('\t')
            .context("invalid write receipt")?;
        found += n.parse::<u64>()?;
        unique += u.parse::<u64>()?;
    }
    written(kind, rows, found, unique).map(Some)
}

fn written(kind: &str, rows: u64, found: u64, unique: u64) -> Result<bool> {
    if found == 0 {
        return Ok(false);
    }
    ensure!(
        rows > 0 && found == rows && unique == rows,
        "partial or duplicate {kind} write ({found} of {rows} rows, {unique} identities)"
    );
    Ok(true)
}

pub(super) async fn stage(conn: &mut PgConnection, path: &Path, kind: &str) -> Result<i64> {
    let (tx, mut rx) = mpsc::channel::<Chunk>(2);
    let mut copy = conn
        .copy_in_raw("COPY pg_temp.mb_stage(kind,raw_bytes,body) FROM STDIN (FORMAT BINARY)")
        .await?;
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, tx, None));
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

fn decode(
    file: File,
    kind: &str,
    tx: mpsc::Sender<Chunk>,
    batch: Option<Uuid>,
) -> Result<(i64, u64)> {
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
                let columnar = match batch {
                    Some(id) => Some((
                        id,
                        sequence
                            .filter(|&s| s > 0)
                            .context("missing replication sequence before data")?,
                    )),
                    None => None,
                };
                count = records(entry, kind, &tx, columnar)?;
            }
            name => bail!("unexpected or duplicate archive member {name}"),
        }
    }
    // tar stops on its end marker. Check the XZ footer and reject trailing streams too.
    let mut decoder = tar.into_inner();
    let mut tail = Vec::new();
    decoder.by_ref().take(1 << 20).read_to_end(&mut tail)?;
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
    columnar: Option<(Uuid, i64)>,
) -> Result<u64> {
    let mut input = BufReader::with_capacity(128 << 10, input);
    let capacity = if columnar.is_some() {
        BATCH_SIZE
    } else {
        BUFFER
    };
    let limit = if columnar.is_some() {
        clickhouse_row_limit(kind)
    } else {
        ROW_LIMIT
    };
    let mut count = 0;
    let mut bytes = Vec::with_capacity(capacity);
    if columnar.is_none() {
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
        if let Some((batch, seq)) = columnar {
            let large = line.len() > capacity;
            if large && !bytes.is_empty() {
                send(tx, std::mem::take(&mut bytes), false)?;
            }
            super::stream::encode(&mut bytes, batch, kind, seq, &line)
                .with_context(|| format!("decode {kind} row {count}"))?;
            if large {
                let raw = line.len();
                line = Vec::new();
                send(tx, std::mem::take(&mut bytes), true)?;
                if raw > ROW_LIMIT {
                    eprintln!("{kind} · wrote large row {count} ({raw} bytes)");
                }
                continue;
            }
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
            send(tx, bytes, false)?;
            bytes = Vec::with_capacity(capacity);
        }
    }
    if columnar.is_none() {
        bytes.extend_from_slice(&(-1_i16).to_be_bytes());
    }
    if !bytes.is_empty() {
        send(tx, bytes, false)?;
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

    #[test]
    fn losing_the_writer_does_not_leave_the_decoder_waiting() {
        let (tx, mut rx) = mpsc::channel(2);
        let writer = std::thread::spawn(move || {
            let chunk: Chunk = rx.blocking_recv().unwrap();
            assert!(chunk.written.is_some());
        });
        assert!(send(&tx, vec![1], true).is_err());
        writer.join().unwrap();
    }

    #[test]
    fn receipts_replay_only_absent_chunks() {
        assert!(!written("release", 3, 0, 0).unwrap());
        assert!(written("release", 3, 3, 3).unwrap());
        // Partial, replayed or duplicate rows fail closed.
        assert!(written("release", 3, 2, 2).is_err());
        assert!(written("release", 3, 6, 3).is_err());
        assert!(written("release", 3, 3, 2).is_err());
        assert!(written("release", 0, 1, 1).is_err());
    }

    #[test]
    fn receipts_read_identities_from_the_chunk() {
        let (batch, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut data = Vec::new();
        for id in [first, second] {
            let line = format!(r#"{{"id":"{id}","title":"A","media":[{{"tracks":[]}}]}}"#);
            super::super::stream::encode(&mut data, batch, "release", 7, line.as_bytes()).unwrap();
        }
        assert_eq!(mbids(&data).unwrap(), [first, second]);
        assert!(mbids(b"{\"mbid\":\"not-a-uuid\"}\n").is_err());
    }

    #[test]
    fn retries_reuse_the_chunk_without_copying() {
        let data = vec![1; BATCH_SIZE];
        let start = data.as_ptr();
        let body = Bytes::from(data);
        assert_eq!(body.clone().as_ptr(), start);
    }

    #[test]
    fn retries_back_off_for_a_few_minutes() {
        assert_eq!(delay(2), Duration::from_secs(4));
        assert_eq!(delay(ATTEMPTS), Duration::from_secs(60));
        let total: Duration = (2..=ATTEMPTS).map(delay).sum();
        assert!(total <= Duration::from_secs(300));
    }
}
