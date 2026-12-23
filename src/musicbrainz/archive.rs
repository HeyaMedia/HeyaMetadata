//! Read verified archives with bounded backpressure, and turn each document
//! into rows. The JSON schema marker normally follows the last row in the tar
//! stream.
use super::stream::{Encoder, Rows, Seen};
use anyhow::{Context, Result, bail, ensure};
use liblzma::{read::XzDecoder, stream::Stream};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};
use tokio::{sync::mpsc, task::JoinHandle};
use uuid::Uuid;

const BUFFER: usize = 1 << 20;
const BATCH_SIZE: usize = 4 * BUFFER;
// Large box sets include all discs, tracks and recording credits on one line.
fn row_limit(kind: &str) -> usize {
    if kind == "release" {
        256 * BUFFER
    } else {
        64 * BUFFER
    }
}

/// Several lines of an archive, and the packet that it belongs to.
pub(super) struct Chunk {
    pub data: Vec<u8>,
    pub sequence: i64,
}

fn send(tx: &mpsc::Sender<Chunk>, data: Vec<u8>, sequence: i64) -> Result<()> {
    tx.blocking_send(Chunk { data, sequence })
        .map_err(|_| anyhow::anyhow!("import stopped"))
}

/// Unpack an archive on a thread of its own. The task ends with the sequence
/// and the number of documents, and fails unless the whole file was read.
pub(super) fn open(
    path: &Path,
    kind: &str,
) -> Result<(mpsc::Receiver<Chunk>, JoinHandle<Result<(i64, u64)>>)> {
    let (tx, rx) = mpsc::channel(2);
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, tx));
    Ok((rx, reader))
}

/// Add the rows of one document, and return its ID with a hash of what is
/// held of it: its own row, relationships and tracks. The size of the source
/// text is left out, and so are the copies of recordings in a release.
pub(super) fn document(kind: &str, line: &[u8], rows: &mut Rows) -> Result<(Uuid, i64)> {
    let mut one = Rows::default();
    Encoder {
        batch: Uuid::nil(),
        sequence: 0,
        seen: &Seen::default(),
    }
    .encode(&mut one, kind, line)
    .with_context(|| {
        let start = String::from_utf8_lossy(&line[..line.len().min(120)]);
        format!("read {kind} {start}")
    })?;
    let own = one
        .items
        .split_inclusive(|&b| b == b'\n')
        .next()
        .context("document without a row")?;
    let own = std::str::from_utf8(own)?;
    let id = own
        .split_once("\"mbid\":\"")
        .and_then(|(_, rest)| rest.get(..36))
        .context("row without an ID")?;
    let mbid = Uuid::parse_str(id)?;
    let mut hash = Sha256::new();
    match own.split_once(",\"raw_bytes\":") {
        Some((before, after)) => {
            hash.update(before);
            hash.update(after.trim_start_matches(|c: char| c.is_ascii_digit()));
        }
        None => hash.update(own),
    }
    let source = format!("\"source_kind\":\"{kind}\",\"source\":\"{id}\"");
    for link in one.links.split_inclusive(|&b| b == b'\n') {
        if std::str::from_utf8(link)?.contains(&source) {
            hash.update(link);
        }
    }
    hash.update(&one.tracks);
    let digest = hash.finalize();
    let hash = i64::from_le_bytes(digest[..8].try_into()?);
    rows.items.append(&mut one.items);
    rows.tracks.append(&mut one.tracks);
    rows.links.append(&mut one.links);
    Ok((mbid, hash))
}

/// Add the rows of one hourly file, which must belong to packet `sequence`.
pub(super) async fn encode(
    path: &Path,
    kind: &str,
    sequence: i64,
    mut rows: Rows,
    mut hashes: Vec<(Uuid, i64)>,
) -> Result<(Rows, Vec<(Uuid, i64)>)> {
    let (mut lines, reader) = open(path, kind)?;
    let name = kind.to_owned();
    let encoder = tokio::task::spawn_blocking(move || {
        while let Some(chunk) = lines.blocking_recv() {
            for line in chunk.data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                hashes.push(document(&name, line, &mut rows)?);
            }
        }
        anyhow::Ok((rows, hashes))
    });
    let encoded = encoder.await??;
    let (found, _) = reader.await??;
    ensure!(
        found == sequence,
        "{kind} expected packet {sequence}, got {found}"
    );
    Ok(encoded)
}

fn number(mut entry: impl Read, current: &mut Option<i64>) -> Result<()> {
    ensure!(current.is_none(), "duplicate archive marker");
    let mut text = String::new();
    entry.by_ref().take(65).read_to_string(&mut text)?;
    ensure!(text.len() <= 64, "invalid archive marker");
    *current = Some(text.trim().parse()?);
    Ok(())
}

fn decode(file: File, kind: &str, tx: mpsc::Sender<Chunk>) -> Result<(i64, u64)> {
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
                let sequence = sequence
                    .filter(|&s| s > 0)
                    .context("missing replication sequence before data")?;
                count = records(entry, kind, &tx, sequence)?;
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

fn records(input: impl Read, kind: &str, tx: &mpsc::Sender<Chunk>, sequence: i64) -> Result<u64> {
    let mut input = BufReader::with_capacity(128 << 10, input);
    let limit = row_limit(kind);
    let mut count = 0;
    let mut bytes = Vec::with_capacity(BATCH_SIZE);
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
        bytes.extend_from_slice(&line);
        bytes.push(b'\n');
        if bytes.len() >= BATCH_SIZE {
            send(tx, bytes, sequence)?;
            bytes = Vec::with_capacity(BATCH_SIZE);
        }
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
            assert_eq!(row_limit(kind), expected * BUFFER);
        }
    }
}
