//! MusicBrainz records in the music tables: reading, searching and updating.
pub(crate) mod api;
mod archive;
mod family;
mod find;
mod kinds;
mod lookups;
mod pg;
mod record;
mod rows;
mod search;
mod snapshot;
mod source;
mod store;
mod stream;
mod update;
mod videos;
mod write;
pub(crate) use pg::{Mirror, Relation};
pub(crate) use search::{ArtistPreview, SearchHit};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use source::Source;
use sqlx::{PgConnection, PgPool};
use std::{path::PathBuf, time::Duration};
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
    /// Reconcile the PostgreSQL tables with a complete signed inventory,
    /// writing only what differs. Downloads LATEST by default.
    Snapshot {
        #[command(flatten)]
        verification: Verification,
        /// Comma-separated types or all, which is the default.
        #[arg(long)]
        types: Option<String>,
        /// Remove records even when more than one percent of a type is gone.
        #[arg(long)]
        allow_removals: bool,
        /// Read SHA256SUMS, its signature and archives from a local snapshot.
        #[arg(long)]
        directory: Option<PathBuf>,
    },
    /// Catch the PostgreSQL tables up from the authenticated hourly feed. Set HEYA_METADATA_METABRAINZ_TOKEN.
    Sync {
        #[command(flatten)]
        verification: Verification,
        /// Read replication-info and json-dumps/json-dump-N/ from a local spool.
        #[arg(long)]
        directory: Option<PathBuf>,
        /// Stop after this many packets. All that the feed has when absent.
        #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
        max_packets: Option<u32>,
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
    /// Show the checkpoint, storage size and per-type feed omissions.
    Status,
    /// Read one source document by type and MusicBrainz UUID.
    Get { kind: String, id: Uuid },
    /// List release groups credited to an artist MBID.
    Groups { artist: Uuid },
    /// List editions belonging to a release-group MBID.
    Releases { group: Uuid },
}

/// The named types, in the order of `TYPES`: recordings before releases,
/// which carry shorter copies of them.
fn selection(spec: Option<&str>) -> Result<Vec<&'static str>> {
    let Some(spec) = spec.filter(|s| *s != "all") else {
        return Ok(TYPES.to_vec());
    };
    let wanted: Vec<&str> = spec.split(',').map(str::trim).collect();
    ensure!(
        wanted.iter().all(|k| TYPES.contains(k)),
        "unknown type, choose from {}",
        TYPES.join(",")
    );
    Ok(TYPES
        .iter()
        .copied()
        .filter(|k| wanted.contains(k))
        .collect())
}

impl Command {
    pub async fn run(self, pool: &PgPool) -> Result<()> {
        // The session lock and temp tables must never return to a pooled connection.
        let mut conn = pool.acquire().await?.detach();
        match self {
            Self::Snapshot {
                verification,
                types,
                allow_removals,
                directory,
            } => {
                let src = Source::new(verification.keyring, directory, false)?;
                snapshot::run(&mut conn, &src, types.as_deref(), allow_removals).await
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
                    src.sweep()?;
                    let mut state = loaded_state(&mut conn).await?;
                    let mut writer = write::Writer::load(&mut conn).await?;
                    let head = src.latest().await?;
                    eprintln!("Replication head {head} · local {}", state.sequence);
                    // A late file can fill an already published hour. Only read
                    // its omitted types, even when the head has not advanced.
                    let start = state.snapshot.max(state.sequence - RECHECK_PACKETS);
                    for n in start + 1..=state.sequence {
                        if let Err(error) =
                            update::packet(&mut conn, &src, &mut writer, &state, n, Some(head))
                                .await
                        {
                            tracing::warn!(
                                packet = n,
                                error = %format!("{error:#}"),
                                "could not read a late MusicBrainz file"
                            );
                        }
                    }
                    let mut applied = 0;
                    while state.sequence < head && max_packets.is_none_or(|max| applied < max) {
                        let next = state.sequence + 1;
                        if !update::packet(&mut conn, &src, &mut writer, &state, next, Some(head))
                            .await?
                        {
                            break;
                        }
                        state.sequence = next;
                        applied += 1;
                    }
                    // Last, and only said when it fails: a late file that is
                    // broken must not hold back the packets after it.
                    if let Err(error) =
                        update::retry_gaps(&mut conn, &src, &mut writer, &state, head).await
                    {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "could not ask again for a missing MusicBrainz packet"
                        );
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
                src.sweep()?;
                let state = loaded_state(&mut conn).await?;
                let mut writer = write::Writer::load(&mut conn).await?;
                update::packet(&mut conn, &src, &mut writer, &state, sequence, None)
                    .await
                    .map(|_| ())
            }
            Self::Status => status(pool).await,
            Self::Get { kind, id } => {
                let doc = loaded(pool).await?.get(&kind, id).await?;
                crate::cli::json(&doc.context("document not found in mirror")?)
            }
            Self::Groups { artist } => list(pool, artist, Relation::Groups).await,
            Self::Releases { group } => list(pool, group, Relation::Releases).await,
        }
    }
}

async fn loaded_state(conn: &mut PgConnection) -> Result<update::State> {
    update::state(conn)
        .await?
        .context("load MusicBrainz with `musicbrainz snapshot` first")
}

async fn loaded(pool: &PgPool) -> Result<Mirror> {
    Mirror::published(pool)
        .await?
        .context("load MusicBrainz with `musicbrainz snapshot` first")
}

async fn list(pool: &PgPool, id: Uuid, relation: Relation) -> Result<()> {
    let mirror = loaded(pool).await?;
    let kind = relation.kind();
    ensure!(mirror.has(kind), "import {kind} first");
    let items: Vec<_> = mirror
        .list(id, relation, None, 0)
        .await?
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    crate::cli::json(&items)
}

/// The applied sequences, and the files that they omitted.
async fn status(pool: &PgPool) -> Result<()> {
    let Some(mirror) = Mirror::published(pool).await? else {
        return crate::cli::json(&serde_json::json!({"checkpoint":null}));
    };
    let mut report = mirror.stats().await?;
    let (snapshot, sequence): (Option<i32>, i32) = sqlx::query_as(
        "SELECT max(sequence) FILTER (WHERE snapshot),max(sequence) FROM musicbrainz_updates",
    )
    .fetch_one(pool)
    .await?;
    report["checkpoint"] = serde_json::json!({"snapshot": snapshot, "sequence": sequence});
    let omissions: Vec<(i32, String)> = sqlx::query_as(
        "SELECT sequence,unnest(missing_kinds) FROM musicbrainz_updates
         WHERE missing_kinds IS NOT NULL ORDER BY 1,2",
    )
    .fetch_all(pool)
    .await?;
    store::report_omissions(
        &mut report,
        sequence.into(),
        omissions
            .iter()
            .map(|(n, kind)| (i64::from(*n), kind.as_str())),
    );
    crate::cli::json(&report)
}
