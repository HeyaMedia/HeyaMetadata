//! Decode one signed archive into the writer session's private staging table.
//! The JSON schema marker normally follows the last row in the tar stream.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use liblzma::{read::XzDecoder, stream::Stream};
use sqlx::PgConnection;
use tokio::sync::mpsc;

const ROW_LIMIT: u64 = 64 << 20;
const BUFFER: usize = 1 << 20;

pub(super) async fn stage(conn: &mut PgConnection, path: &Path, kind: &str) -> Result<i64> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(2);
    let mut copy = conn
        .copy_in_raw("COPY pg_temp.mb_stage(kind,raw_bytes,body) FROM STDIN (FORMAT BINARY)")
        .await?;
    let file = File::open(path)?;
    let name = kind.to_owned();
    let reader = tokio::task::spawn_blocking(move || decode(file, &name, tx));
    while let Some(bytes) = rx.recv().await {
        copy.send(bytes).await?;
    }
    let sequence = match reader.await? {
        Ok(seq) => seq,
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

fn decode(file: File, kind: &str, tx: mpsc::Sender<Vec<u8>>) -> Result<i64> {
    let length = file.metadata()?.len();
    let decoder = XzDecoder::new_stream(file, Stream::new_stream_decoder(128 << 20, 0)?);
    let mut tar = tar::Archive::new(decoder);
    let member = format!("mbdump/{kind}");
    let (mut sequence, mut schema, mut json) = (None, None, None);
    let mut seen = false;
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
                records(entry, kind, &tx)?;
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
    sequence
        .filter(|&s| s > 0)
        .context("invalid replication sequence")
}

// PostgreSQL binary COPY framing avoids reparsing backslashes, tabs or
// quotes in JSON. A jsonb wire value is a version byte followed by JSON.
fn records(input: impl Read, kind: &str, tx: &mpsc::Sender<Vec<u8>>) -> Result<()> {
    let mut input = BufReader::with_capacity(128 << 10, input);
    let mut bytes = Vec::with_capacity(BUFFER);
    bytes.extend_from_slice(b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0");
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = (&mut input)
            .take(ROW_LIMIT + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        ensure!(size as u64 <= ROW_LIMIT, "JSON line exceeds 64 MiB");
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        ensure!(!line.is_empty(), "blank JSON line");
        bytes.extend_from_slice(&3_i16.to_be_bytes());
        bytes.extend_from_slice(&(kind.len() as i32).to_be_bytes());
        bytes.extend_from_slice(kind.as_bytes());
        bytes.extend_from_slice(&4_i32.to_be_bytes());
        bytes.extend_from_slice(&(line.len() as i32).to_be_bytes());
        bytes.extend_from_slice(&(line.len() as i32 + 1).to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&line);
        if bytes.len() >= BUFFER {
            tx.blocking_send(bytes)
                .map_err(|_| anyhow::anyhow!("import stopped"))?;
            bytes = Vec::with_capacity(BUFFER);
        }
    }
    bytes.extend_from_slice(&(-1_i16).to_be_bytes());
    tx.blocking_send(bytes)
        .map_err(|_| anyhow::anyhow!("import stopped"))
}
