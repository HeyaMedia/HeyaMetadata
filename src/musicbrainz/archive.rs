//! Stream verified archives into the chosen destination with bounded backpressure.
//! The JSON schema marker normally follows the last row in the tar stream.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use crate::archive::ClickHouse;
use anyhow::{Context, Result, bail, ensure};
use liblzma::{read::XzDecoder, stream::Stream};
use sqlx::PgConnection;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const BUFFER: usize = 1 << 20;
const ROW_LIMIT: usize = 64 * BUFFER;
const BATCH_SIZE: usize = 16 * BUFFER;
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
        db.execute("INSERT INTO heya_musicbrainz FORMAT JSONEachRow", data)
            .await?;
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
}
