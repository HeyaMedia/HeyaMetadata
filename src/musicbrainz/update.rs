//! Apply hourly packets, one transaction for each.
//!
//! The feed names no deleted or merged records. Those stay until a full
//! snapshot is reconciled.
use super::{
    RECHECK_PACKETS, TYPES, archive,
    source::Source,
    stream::Rows,
    write::{Packet, Writer},
};
use anyhow::{Context, Result, ensure};
use sqlx::PgConnection;
use std::{collections::HashMap, time::Instant};

pub(super) struct State {
    /// The newest packet that a full copy covers.
    pub snapshot: i64,
    /// The newest packet that is in.
    pub sequence: i64,
}

/// Where the tables stand, when something is loaded.
pub(super) async fn state(conn: &mut PgConnection) -> Result<Option<State>> {
    let (snapshot, sequence): (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT max(sequence) FILTER (WHERE snapshot),max(sequence) FROM musicbrainz_updates",
    )
    .fetch_one(conn)
    .await?;
    Ok(sequence.map(|sequence| State {
        snapshot: snapshot.unwrap_or(sequence).into(),
        sequence: sequence.into(),
    }))
}

/// Fetch and apply packet `n`. False when the feed does not have it yet.
pub(super) async fn packet(
    conn: &mut PgConnection,
    src: &Source,
    writer: &mut Writer,
    state: &State,
    n: i64,
    head: Option<i64>,
) -> Result<bool> {
    ensure!(
        n <= state.sequence + 1,
        "expected packet {}",
        state.sequence + 1
    );
    let kinds: Vec<&str> = if n <= state.sequence {
        let missing: Option<Option<Vec<String>>> =
            sqlx::query_scalar("SELECT missing_kinds FROM musicbrainz_updates WHERE sequence=$1")
                .bind(i32::try_from(n)?)
                .fetch_optional(&mut *conn)
                .await?;
        let missing = missing.flatten().unwrap_or_default();
        if missing.is_empty() {
            if head.is_none() {
                tracing::info!(packet = n, "MusicBrainz packet was already applied");
            }
            return Ok(true);
        }
        TYPES
            .iter()
            .copied()
            .filter(|k| missing.iter().any(|m| m == k))
            .collect()
    } else {
        TYPES.to_vec()
    };
    let started = Instant::now();
    let mut rows = Rows::default();
    let mut read = Vec::new();
    let mut hashes = HashMap::new();
    let mut missing = Vec::new();
    for &kind in &kinds {
        let Some(path) = src
            .packet(n, kind)
            .await
            .with_context(|| format!("packet {n} {kind}"))?
        else {
            // MetaBrainz omits unchanged types. Missing signatures, network
            // errors and other HTTP statuses have already failed above.
            missing.push(kind.to_owned());
            continue;
        };
        let held = read.len();
        (rows, read) = archive::encode(&path, kind, n, rows, read)
            .await
            .with_context(|| format!("packet {n} {kind}"))?;
        hashes.extend(read[held..].iter().map(|&(id, hash)| ((kind, id), hash)));
        tokio::fs::remove_file(path).await?;
    }
    if missing.len() == kinds.len() {
        if n <= state.sequence {
            return Ok(true);
        }
        if head.is_some_and(|last| last - n < RECHECK_PACKETS) {
            tracing::info!(
                packet = n,
                "Waiting for the signed files of a MusicBrainz packet"
            );
            return Ok(false);
        }
        // Every hour changes recordings. When no later packet has any, the
        // feed is behind. Otherwise this one was skipped: its records come
        // with their next change, or with the next full export.
        let last = head.unwrap_or(n);
        for later in n + 1..=last {
            if let Some(path) = src.packet(later, "recording").await? {
                tokio::fs::remove_file(path).await?;
                sqlx::query(
                    "INSERT INTO musicbrainz_updates(sequence,snapshot,missing_kinds)
                     VALUES ($1,false,$2)",
                )
                .bind(i32::try_from(n)?)
                .bind(&missing)
                .execute(&mut *conn)
                .await?;
                tracing::warn!(packet = n, "MusicBrainz skipped a packet, noted as a gap");
                return Ok(true);
            }
        }
        tracing::info!(
            packet = n,
            newest = last,
            "The MusicBrainz feed is behind, waiting"
        );
        return Ok(false);
    }
    tracing::info!(packet = n, "Applying MusicBrainz packet");
    let note = Packet { missing: &missing };
    let count = writer
        .apply(conn, n, rows, &hashes, Some(note))
        .await
        .with_context(|| format!("apply packet {n}"))?;
    tracing::info!(
        packet = n,
        records = count.records,
        new = count.new,
        changed = count.changed,
        tracks = count.tracks,
        links = count.links,
        absent_files = missing.len(),
        seconds = started.elapsed().as_secs(),
        "Updated MusicBrainz packet"
    );
    Ok(true)
}

/// A packet none of whose files was published is asked for once a day for this
/// long after it was noted.
const ASKED_DAYS: i32 = 28;

/// Ask again for the whole gaps that are due. A late packet writes only the
/// records that no newer packet has written.
pub(super) async fn retry_gaps(
    conn: &mut PgConnection,
    src: &Source,
    writer: &mut Writer,
    state: &State,
    head: i64,
) -> Result<()> {
    let due: Vec<i32> = sqlx::query_scalar(
        "UPDATE musicbrainz_updates SET asked_at=now()
         WHERE missing_kinds @> $1 AND sequence<=$2
           AND applied_at>now()-make_interval(days=>$3)
           AND coalesce(asked_at<now()-interval '23 hours',true)
         RETURNING sequence",
    )
    .bind(TYPES)
    // The newest hours are looked at on every run.
    .bind(i32::try_from(state.sequence - RECHECK_PACKETS)?)
    .bind(ASKED_DAYS)
    .fetch_all(&mut *conn)
    .await?;
    for n in due {
        packet(conn, src, writer, state, n.into(), Some(head)).await?;
    }
    Ok(())
}
