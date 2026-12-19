//! Optional MusicBrainz source mirror. No worker jobs or catalogue writes.
mod archive;
mod columnar;
mod lookup;
pub(crate) use lookup::{link_artists, local};
mod source;
mod store;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use source::Source;
use sqlx::{PgConnection, PgPool};
use std::{path::PathBuf, time::Duration};
use store::Checkpoint;
use uuid::Uuid;

const TYPES: &[&str] = &[
    "area",
    "artist",
    "event",
    "instrument",
    "label",
    "place",
    "recording",
    "release",
    "release-group",
    "series",
    "work",
];

#[derive(Args)]
pub struct Verification {
    /// Binary OpenPGP keyring containing the MusicBrainz signing key.
    #[arg(long, env = "HEYA_METADATA_MUSICBRAINZ_KEYRING")]
    keyring: PathBuf,
}

#[derive(Subcommand)]
pub enum Command {
    /// Import or reconcile a complete signed inventory. Downloads LATEST by default.
    Snapshot {
        #[command(flatten)]
        verification: Verification,
        /// Comma-separated types or all. Defaults to the existing selection, initially artist,release-group.
        #[arg(long)]
        types: Option<String>,
        /// Read SHA256SUMS, its signature and archives from a local snapshot.
        #[arg(long)]
        directory: Option<PathBuf>,
    },
    /// Catch up from the authenticated hourly feed. Set HEYA_METADATA_METABRAINZ_TOKEN.
    Sync {
        #[command(flatten)]
        verification: Verification,
        /// Read replication-info and json-dumps/json-dump-N/ from a local spool.
        #[arg(long)]
        directory: Option<PathBuf>,
        /// Maximum number of consecutive packets per run.
        #[arg(long,default_value_t=24,value_parser=clap::value_parser!(u32).range(1..=168))]
        max_packets: u32,
        /// Repeat hourly, stopping on error.
        #[arg(long)]
        follow: bool,
    },
    /// Import a local signed hourly packet or fill a recorded gap.
    Apply {
        #[command(flatten)]
        verification: Verification,
        #[arg(value_parser=clap::value_parser!(i64).range(1..))]
        sequence: i64,
        /// Directory containing the .tar.xz and .tar.xz.asc pairs for this hour.
        directory: PathBuf,
    },
    /// Resolve artist placeholders using only MusicBrainz URL relationships in the mirror.
    LinkArtists {
        /// Check only neighbours of this Heya artist.
        #[arg(long)]
        artist: Option<Uuid>,
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(i64).range(1..=500))]
        limit: i64,
    },
    /// Remove superseded ClickHouse batches after a 24-hour grace period.
    Prune,
    /// Show the checkpoint, storage size and unconfirmed missing files.
    Status,
    /// Read one source document by type and MusicBrainz UUID.
    Get { kind: String, id: Uuid },
    /// List release groups credited to an artist MBID.
    Groups { artist: Uuid },
    /// List editions belonging to a release-group MBID.
    Releases { group: Uuid },
}

fn selection(spec: Option<&str>, existing: Option<&Checkpoint>) -> Result<Vec<String>> {
    let mut kinds: Vec<String> = match (spec, existing) {
        (None, Some(old)) => return Ok(old.kinds.clone()),
        (Some("all"), _) => TYPES.iter().map(|k| k.to_string()).collect(),
        _ => spec
            .unwrap_or("artist,release-group")
            .split(',')
            .map(|s| s.trim().to_owned())
            .collect(),
    };
    kinds.sort();
    kinds.dedup();
    ensure!(
        kinds.iter().all(|s| TYPES.contains(&s.as_str())),
        "unknown type, choose from {}",
        TYPES.join(",")
    );
    if let Some(old) = existing {
        ensure!(
            old.kinds.iter().all(|k| kinds.contains(k)),
            "include all previously imported types"
        );
    }
    Ok(kinds)
}

impl Command {
    pub async fn run(self, pool: &PgPool) -> Result<()> {
        // The session lock and temp tables must never return to a pooled connection.
        let mut conn = pool.acquire().await?.detach();
        match self {
            Self::Snapshot {
                verification,
                types,
                directory,
            } => {
                let src = Source::new(verification.keyring, directory, false)?;
                store::lock(&mut conn).await?;
                let old = store::checkpoint(&mut conn).await?;
                let kinds = selection(types.as_deref(), old.as_ref())?;
                let inventory = src.inventory().await?;
                let mut sequence = None;
                for kind in &kinds {
                    let path = src.snapshot(&inventory, kind).await?;
                    let n = archive::stage(&mut conn, &path, kind)
                        .await
                        .with_context(|| format!("stage {kind}"))?;
                    tokio::fs::remove_file(path).await?;
                    ensure!(
                        sequence.replace(n).is_none_or(|s| s == n),
                        "mixed snapshot sequences"
                    );
                    if let Some(old) = &old {
                        ensure!(n >= old.snapshot, "older than the last inventory");
                        ensure!(
                            kinds == old.kinds || n >= old.sequence,
                            "pause sync until a snapshot covers the checkpoint before adding types"
                        );
                    }
                }
                let n = sequence.context("empty snapshot")?;
                store::publish(&mut conn, old.as_ref(), n, Some(&kinds), &[]).await
            }
            Self::Sync {
                verification,
                directory,
                max_packets,
                follow,
            } => {
                let src = Source::new(verification.keyring, directory, true)?;
                loop {
                    store::lock(&mut conn).await?;
                    let mut state = store::required(&mut conn).await?;
                    let head = src.latest().await?;
                    eprintln!("Replication head {head} · local {}", state.sequence);
                    for _ in 0..max_packets {
                        if state.sequence >= head {
                            break;
                        }
                        let next = state.sequence + 1;
                        if !packet(&mut conn, &src, &state, next, Some(head)).await? {
                            break;
                        }
                        state.sequence = next;
                    }
                    if !follow {
                        return Ok(());
                    }
                    // Release the writer lock and the connection between polls.
                    drop(conn);
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    conn = pool.acquire().await?.detach();
                }
            }
            Self::Apply {
                verification,
                sequence,
                directory,
            } => {
                let src = Source::new(verification.keyring, Some(directory), false)?;
                store::lock(&mut conn).await?;
                let state = store::required(&mut conn).await?;
                packet(&mut conn, &src, &state, sequence, None)
                    .await
                    .map(|_| ())
            }
            Self::LinkArtists {
                artist,
                after,
                limit,
            } => {
                drop(conn);
                crate::cli::json(&lookup::link_artists(pool, artist, after, limit).await?)
            }
            Self::Prune => {
                store::lock(&mut conn).await?;
                columnar::prune(&mut conn).await
            }
            Self::Status => store::status(&mut conn).await,
            Self::Get { kind, id } => store::get(&mut conn, &kind, id).await,
            Self::Groups { artist } => store::list(&mut conn, artist, true).await,
            Self::Releases { group } => store::list(&mut conn, group, false).await,
        }
    }
}

async fn packet(
    conn: &mut PgConnection,
    src: &Source,
    state: &Checkpoint,
    n: i64,
    head: Option<i64>,
) -> Result<bool> {
    ensure!(
        n <= state.sequence + 1,
        "expected packet {}",
        state.sequence + 1
    );
    let kinds = if n <= state.sequence {
        let gaps = store::gaps(conn, n).await?;
        if gaps.is_empty() {
            eprintln!("Packet {n} already covered");
            return Ok(true);
        }
        gaps
    } else {
        state.kinds.clone()
    };
    let mut missing = Vec::new();
    for kind in &kinds {
        let Some(path) = src
            .packet(n, kind)
            .await
            .with_context(|| format!("packet {n} {kind}"))?
        else {
            // A quiet stream may have no file. Give recent sequences time to
            // publish, and never trust an hour with no signed evidence at all.
            if head.is_none_or(|last| last - n < 2) {
                eprintln!("Waiting for packet {n} {kind} to publish · checkpoint unchanged");
                return Ok(false);
            }
            eprintln!("Packet {n} {kind} unavailable · recording a gap");
            missing.push(kind.clone());
            continue;
        };
        let observed = archive::stage(conn, &path, kind).await?;
        tokio::fs::remove_file(path).await?;
        ensure!(observed == n, "{kind} expected packet {n}, got {observed}");
    }
    ensure!(
        missing.len() < kinds.len(),
        "no signed data for packet {n}, retry or reconcile with a snapshot"
    );
    store::publish(conn, Some(state), n, None, &missing).await?;
    Ok(true)
}

pub(crate) fn read_enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_READ").as_deref() == Ok("true")
}
