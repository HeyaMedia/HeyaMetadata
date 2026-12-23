//! Optional MusicBrainz source mirror. No worker jobs or catalogue writes.
mod archive;
mod columnar;
mod compare;
mod direct;
mod load;
mod pg;
mod stream;
pub(crate) use direct::{enabled as clickhouse_enabled, init};
pub(crate) use pg::{Mirror, Relation};
mod find;
mod lookup;
pub(crate) use find::{hydrate, results, searches};
pub(crate) use lookup::{facts, link_artists};
mod search;
mod snapshot;
pub(crate) use search::{ArtistPreview, Find, SearchHit, maintain_ranking};
mod record;
mod source;
mod store;
mod update;
mod videos;
#[allow(unused_imports)] // For the change feed.
pub(crate) use update::take_changed;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use source::Source;
use sqlx::PgPool;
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
    /// Reconcile the PostgreSQL tables with a complete signed inventory,
    /// writing only what differs. Downloads LATEST by default.
    Snapshot {
        #[command(flatten)]
        verification: Verification,
        /// Comma-separated types or all. Defaults to the existing selection.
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
    /// Copy the published ClickHouse mirror into the PostgreSQL `mb` tables.
    /// A rerun continues where the last one stopped.
    LoadPostgres {
        /// Empty the `mb` schema and load from the start.
        #[arg(long)]
        restart: bool,
        /// Records per query and transaction. Releases use a quarter, tracks and links four times it.
        #[arg(long,default_value_t=20_000,value_parser=clap::value_parser!(u32).range(100..=100_000))]
        page: u32,
    },
    /// Compare record counts and random records between ClickHouse and the `mb` tables.
    ComparePostgres {
        /// Records compared per kind.
        #[arg(long, default_value_t = 200)]
        records: usize,
    },
    /// Show the checkpoint, storage size and per-type feed omissions.
    Status,
    /// Recompute the artists' latest release dates.
    Rank,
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
                allow_removals,
                directory,
            } => {
                let src = Source::new(verification.keyring, directory, false)?;
                snapshot::run(&mut conn, pool, &src, types.as_deref(), allow_removals).await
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
                    let mut state = update::state(&mut conn).await?;
                    let mut known = update::prepare(&mut conn).await?;
                    let head = src.latest().await?;
                    eprintln!("Replication head {head} · local {}", state.sequence);
                    // A late file can fill an already published hour. Only read
                    // its omitted types, even when the head has not advanced.
                    let first = state.sequence;
                    let start = state.snapshot.max(state.sequence - RECHECK_PACKETS);
                    for n in start + 1..=state.sequence {
                        update::packet(&mut conn, &src, &mut known, &state, n, Some(head)).await?;
                    }
                    let mut applied = 0;
                    while state.sequence < head && max_packets.is_none_or(|max| applied < max) {
                        let next = state.sequence + 1;
                        if !update::packet(&mut conn, &src, &mut known, &state, next, Some(head))
                            .await?
                        {
                            break;
                        }
                        state.sequence = next;
                        applied += 1;
                    }
                    // Records with a Heya entity follow what was just applied.
                    if crate::catalog::served::ON {
                        crate::catalog::changed(pool).await?;
                    }
                    if state.sequence > first {
                        // While following, once a day is enough.
                        search::refresh_ranking(pool, follow).await?;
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
                let state = update::state(&mut conn).await?;
                let mut known = update::prepare(&mut conn).await?;
                update::packet(&mut conn, &src, &mut known, &state, sequence, None)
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
            Self::LoadPostgres { restart, page } => {
                load::run(&mut conn, restart, page as usize).await
            }
            Self::ComparePostgres { records } => compare::run(pool, records).await,
            Self::Status => status(pool).await,
            Self::Rank => search::refresh_ranking(pool, false).await,
            Self::Get { kind, id } => {
                let doc = loaded(pool).await?.get(&kind, id).await?;
                crate::cli::json(&doc.context("document not found in mirror")?)
            }
            Self::Groups { artist } => list(pool, artist, Relation::Groups).await,
            Self::Releases { group } => list(pool, group, Relation::Releases).await,
        }
    }
}

async fn loaded(pool: &PgPool) -> Result<Mirror> {
    Mirror::open(pool)
        .await?
        .context("load MusicBrainz with `musicbrainz load-postgres` first")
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

/// The sequences in `mb.update`, and the files that they omitted.
async fn status(pool: &PgPool) -> Result<()> {
    let Some(mirror) = Mirror::open(pool).await? else {
        return crate::cli::json(&serde_json::json!({"checkpoint":null}));
    };
    let mut report = mirror.stats().await?;
    let (snapshot, sequence): (Option<i32>, i32) =
        sqlx::query_as("SELECT max(sequence) FILTER (WHERE snapshot),max(sequence) FROM mb.update")
            .fetch_one(pool)
            .await?;
    report["checkpoint"] = serde_json::json!({"snapshot": snapshot, "sequence": sequence});
    let omissions: Vec<(i32, String)> = sqlx::query_as(
        "SELECT sequence,unnest(missing) FROM mb.update WHERE missing IS NOT NULL ORDER BY 1,2",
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

pub(crate) fn read_enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_READ").as_deref() == Ok("true")
}

pub(crate) async fn initialized(pool: &PgPool) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mb.update)")
            .fetch_one(pool)
            .await?,
    )
}
