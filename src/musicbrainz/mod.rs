//! Optional MusicBrainz source mirror. No worker jobs or catalogue writes.
mod archive;
mod cache;
mod check;
mod columnar;
mod direct;
mod stream;
pub(crate) use columnar::Mirror;
pub(crate) use direct::{enabled as clickhouse_enabled, init};
pub(crate) use store::Relation;
mod find;
mod lookup;
pub(crate) use find::{results, searches};
pub(crate) use lookup::{facts, link_artists};
mod search;
pub(crate) use search::{ArtistPreview, SearchHit, maintain_ranking};
mod record;
mod source;
mod store;
mod videos;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use source::Source;
use sqlx::{PgConnection, PgPool};
use std::{path::PathBuf, time::Duration};
use store::Checkpoint;
use uuid::Uuid;

// Revisit recent 404s without holding back unrelated signed updates.
const RECHECK_PACKETS: i64 = 2;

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
        /// Publish each verified type independently when seeding an empty or matching ClickHouse snapshot.
        #[arg(long)]
        progressive: bool,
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
    /// Show the checkpoint, storage size and per-type feed omissions.
    Status,
    /// Write a sample from an archive, rebuild it and compare every field.
    Check {
        kind: String,
        archive: PathBuf,
        #[arg(long, default_value_t = 500)]
        records: usize,
    },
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
                progressive,
                directory,
            } => {
                let src = Source::new(verification.keyring, directory, false)?;
                store::lock(&mut conn).await?;
                if direct::enabled() {
                    direct::init(&crate::archive::ClickHouse::connect()?).await?;
                }
                let old = store::checkpoint(&mut conn).await?;
                let kinds = selection(types.as_deref(), old.as_ref())?;
                let inventory = src.inventory().await?;
                let mut upload = if direct::enabled() {
                    Some(direct::Upload::start().await?)
                } else {
                    None
                };
                ensure!(
                    !progressive || upload.is_some(),
                    "progressive import requires ClickHouse"
                );
                let mut sequence = None;
                let mut ordered = kinds.clone();
                let mut published = Vec::new();
                if let Some(u) = &mut upload {
                    let same = !inventory.date.is_empty() && inventory.date == u.manifest.inventory;
                    if same && old.as_ref().is_some_and(|c| c.kinds == kinds) {
                        eprintln!("Snapshot {} already published", inventory.date);
                        return Ok(());
                    }
                    if progressive {
                        if let Some(c) = &old {
                            ensure!(
                                c.snapshot == c.sequence,
                                "pause hourly sync before extending the baseline"
                            );
                            if same {
                                published.clone_from(&c.kinds);
                                sequence = Some(c.snapshot);
                            }
                        }
                        ordered.sort_by_key(|k| match k.as_str() {
                            "artist" => 0,
                            "release-group" => 1,
                            "release" => 3,
                            _ => 2,
                        });
                    }
                }
                let mut pending = Vec::new();
                for kind in &ordered {
                    if published.contains(kind) {
                        continue;
                    }
                    eprintln!("Verifying {kind} archive");
                    let path = src.snapshot(&inventory, kind).await?;
                    let n = match &mut upload {
                        Some(u) => u.add(&path, kind).await,
                        None => archive::stage(&mut conn, &path, kind).await,
                    }
                    .with_context(|| format!("import {kind}"))?;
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
                    if progressive {
                        pending.push(kind.clone());
                        // A newer inventory must replace every previously
                        // published type before it can extend the subscription.
                        if published.is_empty()
                            && old
                                .as_ref()
                                .is_some_and(|c| !c.kinds.iter().all(|k| pending.contains(k)))
                        {
                            continue;
                        }
                        let extend = !published.is_empty();
                        published.append(&mut pending);
                        published.sort();
                        let u = upload.as_mut().context("missing upload")?;
                        u.manifest.inventory = inventory.date.clone();
                        u.finish(n, Some(&published), &[], extend).await?;
                    }
                }
                let n = sequence.context("empty snapshot")?;
                match upload {
                    Some(_) if progressive => Ok(()),
                    Some(mut u) => {
                        u.manifest.inventory = inventory.date;
                        u.finish(n, Some(&kinds), &[], false).await
                    }
                    None => store::publish(&mut conn, old.as_ref(), n, Some(&kinds), &[]).await,
                }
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
                    // A late file can fill an already published hour. Only read
                    // its omitted types, even when the head has not advanced.
                    let start = state.snapshot.max(state.sequence - RECHECK_PACKETS);
                    for n in start + 1..=state.sequence {
                        packet(&mut conn, &src, &state, n, Some(head)).await?;
                    }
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
                direct::prune().await
            }
            Self::Status => store::status(&mut conn).await,
            Self::Check {
                kind,
                archive,
                records,
            } => check::run(&archive, &kind, records).await,
            Self::Get { kind, id } => store::get(&mut conn, &kind, id).await,
            Self::Groups { artist } => {
                store::list(&mut conn, artist, store::Relation::Groups).await
            }
            Self::Releases { group } => {
                store::list(&mut conn, group, store::Relation::Releases).await
            }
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
        let gaps = if direct::enabled() {
            direct::Manifest::load(&crate::archive::ClickHouse::connect()?)
                .await?
                .gaps
                .remove(&n)
                .unwrap_or_default()
        } else {
            store::gaps(conn, n).await?
        };
        if gaps.is_empty() {
            if head.is_none() {
                eprintln!("Packet {n} already covered");
            }
            return Ok(true);
        }
        gaps
    } else {
        state.kinds.clone()
    };
    let mut upload = None;
    let mut missing = Vec::new();
    for kind in &kinds {
        let Some(path) = src
            .packet(n, kind)
            .await
            .with_context(|| format!("packet {n} {kind}"))?
        else {
            // MetaBrainz omits unchanged types. Missing signatures, network
            // errors and other HTTP statuses have already failed above.
            missing.push(kind.clone());
            continue;
        };
        if upload.is_none() && direct::enabled() {
            upload = Some(direct::Upload::start().await?);
        }
        let observed = match &mut upload {
            Some(u) => u.add(&path, kind).await?,
            None => archive::stage(conn, &path, kind).await?,
        };
        tokio::fs::remove_file(path).await?;
        ensure!(observed == n, "{kind} expected packet {n}, got {observed}");
    }
    if missing.len() == kinds.len() {
        if n <= state.sequence {
            // No late arrivals. Leave the existing publication intact.
            return Ok(true);
        }
        if head.is_some_and(|last| last - n < RECHECK_PACKETS) {
            eprintln!("Waiting for signed data for packet {n} · checkpoint unchanged");
            return Ok(false);
        }
        anyhow::bail!("no signed data for packet {n}, retry or reconcile with a snapshot");
    }
    if !missing.is_empty() {
        eprintln!("Packet {n} has no file for {}", missing.join(", "));
    }
    match upload {
        Some(mut u) => u.finish(n, None, &missing, false).await?,
        None => store::publish(conn, Some(state), n, None, &missing).await?,
    }
    Ok(true)
}

pub(crate) fn read_enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_READ").as_deref() == Ok("true")
}

pub(crate) async fn initialized(pool: &PgPool) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    Ok(store::checkpoint(&mut conn).await?.is_some())
}
