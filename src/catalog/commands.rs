use super::{coverage, lookup};
use crate::cli::json;
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use riverqueue::Client;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Args)]
pub struct Catalog {
    #[arg(long, default_value = "en-US", global = true)]
    language: String,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Publish one reviewed book edition or audiobook recording from a local JSON extract.
    ImportBook { file: std::path::PathBuf },
    /// Fetch AniDB's daily title list once, or import a local XML or XML.gz file.
    SyncAnimeTitles {
        #[arg(long)]
        file: Option<std::path::PathBuf>,
    },
    /// Find a title or multilingual alias in the local AniDB index.
    AnimeTitles { query: String },
    /// Compare versions of a recording on other providers without linking them.
    RecordingMatches { id: Uuid },
    /// Fetch explicit provider IDs or apply a reviewed coverage plan using a running worker.
    Seed { file: std::path::PathBuf },
    /// Queue missing provider sections for all published records, or one UUID.
    Enrich { id: Option<Uuid> },
    /// Report saved metadata, typed references, and paged gaps as JSON.
    Coverage {
        #[arg(long, value_enum)]
        domain: Option<coverage::Domain>,
        /// Scope to a movie, TV series, anime, artist, release group, or release UUID.
        #[arg(long)]
        id: Option<Uuid>,
        /// Maximum items per domain and gap type (1–100).
        #[arg(long, default_value_t = 25)]
        limit: i64,
        /// Offset applied to each domain and gap type.
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Export unattempted lookups for one owner. Review the JSON before running catalog seed.
    CoveragePlan {
        /// Scope to a movie, TV series, anime, artist, release group, or release UUID.
        #[arg(long)]
        id: Uuid,
        /// Maximum number of lookups (1–100).
        #[arg(long)]
        limit: i64,
        /// A provider configured on the running worker. Repeat for each allowed provider.
        #[arg(long, required = true, value_enum)]
        provider: Vec<coverage::Provider>,
    },
    /// Index Anime Lists recommendation IDs and import the selected series.
    AnimeLists {
        /// Use a complete local anime-list-mini.json instead of downloading it.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        #[arg(required = true)]
        ids: Vec<Uuid>,
    },
    /// List failed sources without disclosing search terms or fingerprints.
    Failures {
        #[arg(long, default_value_t = 25)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Permit one resubmission for a failed search or fingerprint after fixing the provider.
    AllowResubmit { source: i32 },
    /// Read duration and compressed Chromaprint JSON from standard input.
    Fingerprint {
        #[arg(long)]
        retry: bool,
    },
    /// Compare a JSON batch of known IDs and revisions.
    Batch { input: String },
    /// Read a page of committed catalog events.
    Changes {
        #[arg(long)]
        stream_id: Option<Uuid>,
        #[arg(long)]
        after: Option<i64>,
        #[arg(long)]
        limit: Option<i64>,
    },
    /// Rotate the stream ID after restoring an older backup.
    ResetStream,
    /// Retry a failed initial lookup by primary ID, before an item exists.
    RetrySource { evidence: String },
    /// Apply a reviewed orders, anidb or anime_lists extract to one series.
    Import {
        id: Uuid,
        source: String,
        path: std::path::PathBuf,
    },
    /// Merge one record into another, or retire it.
    Correct {
        #[arg(value_parser=["merge","retire"])]
        action: String,
        id: Uuid,
        #[arg(long)]
        target: Option<Uuid>,
    },
    /// Page a relationship without fetching the referenced titles.
    Links {
        id: Uuid,
        #[arg(long)]
        relation: Option<String>,
        #[arg(long)]
        order: Option<String>,
        #[arg(long)]
        season: Option<i32>,
        #[arg(long)]
        number: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long, default_value_t = 25)]
        limit: i64,
    },
    /// Select a candidate from a CLI discovery.
    Select { candidate: Uuid },
    /// Resolve structured JSON evidence using the HTTP discovery contract.
    Discover { evidence: String },
    /// Search saved names, exact IDs and the published MusicBrainz mirror.
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        year: Option<i32>,
    },
    /// Read a saved record or start a lookup for a verified link.
    Get { id: Uuid },
    /// Inspect grouped releases, original UUIDs and the matching evidence.
    Discography { artist: Uuid },
    /// Review one artist's release grouping. Only the supplied UUIDs are affected.
    Grouping {
        #[arg(value_parser=["join","separate","reset"])]
        action: String,
        artist: Uuid,
        #[arg(required=true,num_args=1..=100)]
        members: Vec<Uuid>,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        reason: String,
    },
    /// Fetch one missing or expired section.
    Ensure {
        id: Uuid,
        #[arg(long, default_value = "detail")]
        section: String,
    },
    /// Give one failed section a fresh retry budget.
    Retry {
        id: Uuid,
        #[arg(long, default_value = "detail")]
        section: String,
    },
}

impl Catalog {
    pub async fn run(self, pool: &PgPool) -> Result<()> {
        let lang = match self.command {
            Action::Search { .. }
            | Action::Links { .. }
            | Action::Batch { .. }
            | Action::Get { .. } => lookup::read_locale(Some(&self.language)),
            _ => lookup::locale(Some(&self.language)),
        }
        .context("unsupported language")?;
        let jobs = Client::builder(pool.clone()).build()?;
        let retry = matches!(self.command, Action::Retry { .. });
        match self.command {
            Action::ImportBook { file } => json(&super::books::import(pool, &file).await?),
            Action::SyncAnimeTitles { file } => {
                json(&super::anime::titles::sync(pool, file.as_deref()).await?)
            }
            Action::AnimeTitles { query } => json(&super::anime::titles::find(pool, &query).await?),
            Action::RecordingMatches { id } => json(
                &super::recordings::matches(pool, id)
                    .await?
                    .context("unknown recording")?,
            ),
            Action::Enrich { id } => json(&super::enrichment::backfill(pool, id).await?),
            Action::Seed { file } => json(&super::seed::run(pool, &jobs, lang, &file).await?),
            Action::Coverage {
                domain,
                id,
                limit,
                offset,
            } => json(&coverage::report(pool, lang, domain, id, limit, offset).await?),
            Action::CoveragePlan {
                id,
                limit,
                provider,
            } => json(&coverage::plan(pool, lang, id, limit, &provider).await?),
            Action::AnimeLists { ids, file } => {
                super::anime_sources::fetch_lists(pool, &ids, file.as_deref()).await
            }
            Action::Failures { limit, offset } => {
                anyhow::ensure!((1..=100).contains(&limit) && offset >= 0, "invalid page");
                let failures: Vec<sqlx::types::Json<serde_json::Value>> = sqlx::query_scalar(
                    "SELECT to_jsonb(f) FROM (SELECT s.id AS source,s.provider,s.section,
                       i.uuid AS entity_id,s.attempts,s.error,s.checked_at
                     FROM sources s LEFT JOIN items i ON i.id=s.item_id
                     WHERE s.state='failed' ORDER BY s.checked_at,s.id OFFSET $1 LIMIT $2) f",
                )
                .bind(offset)
                .bind(limit)
                .fetch_all(pool)
                .await?;
                json(&failures)
            }
            Action::AllowResubmit { source } => {
                let changed = sqlx::query(
                    "UPDATE sources SET state='missing',checked_at=now()-interval '1 year',changed_at=NULL
                     WHERE id=$1 AND state='failed' AND starts_with(section,'search_')",
                )
                .bind(source)
                .execute(pool)
                .await?;
                anyhow::ensure!(changed.rows_affected() == 1, "expected one failed search");
                Ok(())
            }
            Action::Fingerprint { retry } => {
                use std::io::Read;
                let input = serde_json::from_reader(std::io::stdin().lock().take(70000))?;
                json(&super::fingerprint::discover(pool, &jobs, Uuid::nil(), &input, retry).await?)
            }
            Action::RetrySource { evidence } => {
                let d: lookup::Discovery = serde_json::from_str(&evidence)?;
                let lang = lookup::locale(d.language.as_deref().or(Some(lang)))
                    .context("unsupported language")?;
                let key = lookup::primary(&d.kind, &d.ids, lang).context("missing primary ID")?;
                json(&lookup::request(pool, &jobs, Uuid::nil(), &key, None, true).await?)
            }
            Action::ResetStream => {
                let id: Uuid =
                    sqlx::query_scalar("UPDATE service SET uuid=gen_random_uuid() RETURNING uuid")
                        .fetch_one(pool)
                        .await?;
                json(&id)
            }
            Action::Changes {
                stream_id,
                after,
                limit,
            } => {
                let cursor = super::sync::Cursor {
                    stream_id,
                    after,
                    limit,
                };
                anyhow::ensure!(cursor.valid(), "invalid cursor");
                json(
                    &super::sync::changes(pool, &cursor)
                        .await?
                        .context("reset cursor")?,
                )
            }
            Action::Batch { input } => {
                let b: super::sync::Batch = serde_json::from_str(&input)?;
                anyhow::ensure!(b.valid(), "invalid batch");
                let lang = lookup::read_locale(b.language.as_deref().or(Some(lang)))
                    .context("unsupported language")?;
                json(&super::sync::batch(pool, lang, &b.items).await?)
            }
            Action::Import { id, source, path } => {
                anyhow::ensure!(
                    std::fs::metadata(&path)?.len() <= 16 * 1024 * 1024,
                    "extract is too large"
                );
                super::anime::import(pool, id, &source, &std::fs::read(path)?).await
            }
            Action::Correct { action, id, target } => correct(pool, &action, id, target).await,
            Action::Links {
                id,
                relation,
                order,
                season,
                number,
                offset,
                limit,
            } => {
                anyhow::ensure!(
                    (1..=100).contains(&limit) && (0..=100_000).contains(&offset),
                    "invalid page"
                );
                let id = super::access::open_id(pool, id).await?;
                let item: Option<i32> = sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
                let found = super::read::records(pool, item.as_slice(), lang)
                    .await?
                    .pop()
                    .context("not cached")?;
                let links: Vec<_> = found
                    .links
                    .into_iter()
                    .filter(|link| relation.as_ref().is_none_or(|r| &link.relation == r))
                    .filter(|link| {
                        (order.is_none() && season.is_none() && number.is_none())
                            || link.placements.iter().any(|p| {
                                order.as_ref().is_none_or(|o| &p.scheme == o)
                                    && season.is_none_or(|s| p.season == s)
                                    && number.as_ref().is_none_or(|n| &p.episode == n)
                            })
                    })
                    .skip(offset as usize)
                    .take(limit as usize)
                    .collect();
                json(&links)
            }
            Action::Select { candidate } => {
                json(&lookup::select(pool, &jobs, Uuid::nil(), candidate).await?)
            }
            Action::Discover { evidence } => {
                let mut d: lookup::Discovery = serde_json::from_str(&evidence)?;
                d.language.get_or_insert(lang.into());
                json(&lookup::discover(pool, &jobs, Uuid::nil(), &d).await?)
            }
            Action::Search { query, kind, year } => {
                json(&lookup::search(pool, &query, kind.as_deref(), lang, year, 20, 0).await?)
            }
            Action::Get { id } => {
                use super::access::Detail;
                match super::access::detail(pool, &jobs, Uuid::nil(), id, lang).await? {
                    Detail::Saved(item) => json(&*item),
                    Detail::Lookup(decision) => json(&decision),
                    Detail::Retired(Some(next)) => anyhow::bail!("record moved to {next}"),
                    Detail::Retired(None) => anyhow::bail!("retired"),
                    _ => anyhow::bail!("not cached"),
                }
            }
            Action::Discography { artist } => json(
                &super::discography::read(pool, super::access::open_id(pool, artist).await?)
                    .await?
                    .context("unknown artist")?,
            ),
            Action::Grouping {
                action,
                artist,
                members,
                actor,
                reason,
            } => {
                super::discography::review(pool, artist, &members, &action, &actor, &reason)
                    .await?;
                json(
                    &super::discography::read(pool, artist)
                        .await?
                        .context("unknown artist")?,
                )
            }
            Action::Ensure { id, section } | Action::Retry { id, section } => json(
                &lookup::ensure_section(pool, &jobs, Uuid::nil(), id, lang, &section, retry)
                    .await?,
            ),
        }
    }
}

async fn correct(pool: &PgPool, action: &str, id: Uuid, target: Option<Uuid>) -> Result<()> {
    anyhow::ensure!(
        (action == "retire") == target.is_none() && target != Some(id),
        "invalid correction"
    );
    let mut tx = pool.begin().await?;
    let found = "SELECT id,kind::text FROM items WHERE uuid=$1 FOR UPDATE";
    let (from, kind): (i32, String) = sqlx::query_as(found)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("unknown record")?;
    if let Some(target) = target {
        let (into, other): (i32, String) = sqlx::query_as(found)
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown target")?;
        anyhow::ensure!(kind == other, "target must be of the same kind");
        crate::items::merge(&mut tx, from, into).await?;
    } else {
        sqlx::query("INSERT INTO pending_change(item_uuid,action) VALUES($1,'removed')")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM items WHERE id=$1")
            .bind(from)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
