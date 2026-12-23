//! Hybrid provider storage. PostgreSQL owns publication and the pointer to
//! each verified observation. ClickHouse owns full historical evidence.
pub(crate) mod answers;
pub(crate) mod catalog;
pub(crate) fn catalog_enabled() -> bool {
    std::env::var("HEYA_METADATA_CATALOG_STORAGE").as_deref() == Ok("clickhouse")
}

mod client;
mod cost;
pub(crate) mod evidence;
pub(crate) mod migrate;
pub(crate) use client::{ClickHouse, transient};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// Log what each ClickHouse table and its indexes take.
pub(crate) async fn log_sizes() -> Result<()> {
    let rows = ClickHouse::connect()?
        .query(
            "SELECT concat(p.table,' rows=',toString(p.rows),
                 ' disk=',formatReadableSize(p.disk),' columns=',formatReadableSize(p.packed),
                 ' unpacked=',formatReadableSize(p.raw),' indexes=',formatReadableSize(i.bytes))
             FROM (SELECT table,sum(rows) AS rows,sum(bytes_on_disk) AS disk,
                     sum(data_compressed_bytes) AS packed,sum(data_uncompressed_bytes) AS raw
                 FROM system.parts WHERE active AND database=currentDatabase() GROUP BY table) p
             LEFT JOIN (SELECT table,sum(data_compressed_bytes) AS bytes
                 FROM system.data_skipping_indices WHERE database=currentDatabase()
                 GROUP BY table) i ON i.table=p.table
             ORDER BY p.disk DESC FORMAT TSVRaw",
            &[],
            vec![],
        )
        .await?;
    for row in rows.lines() {
        tracing::info!("ClickHouse table {row}");
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum Command {
    /// Create the archive tables in a dedicated ClickHouse database.
    Init,
    /// Initialize tables and enable verified source offload and raw delivery.
    Enable,
    /// Verify active observations, legacy movie responses and the AniDB index.
    Verify,
    /// Stop new offloads, restore archived source facts and pause delivery.
    Restore,
    /// Summarize observation and relationship history by provider and kind.
    Analytics,
    /// Return the current evidence for a Heya UUID, by source key.
    Evidence { entity: Uuid },
    /// Archive existing successful sources in a bounded number of batches.
    Backfill {
        #[arg(long,default_value_t=20,value_parser=clap::value_parser!(i64).range(1..=10000))]
        batches: i64,
    },
    /// Deliver deferred observations.
    Flush,
    /// Copy saved answers, movie responses and AniDB titles from ClickHouse.
    CopyPostgres {
        /// Read the old answers again from the start.
        #[arg(long)]
        restart: bool,
    },
    /// Compare random copied answers with ClickHouse by checksum.
    CheckPostgres {
        #[arg(long,default_value_t=500,value_parser=clap::value_parser!(u32).range(1..=2000))]
        sample: u32,
    },
    /// Report storage.
    Status,
    /// Read the newest archived response for a provider and Heya entity.
    Get {
        provider: String,
        entity: Uuid,
        #[arg(long)]
        normalized: bool,
    },
}

impl Command {
    pub async fn run(self, pool: &PgPool) -> Result<()> {
        match self {
            Self::Init | Self::Enable => {
                let db = ClickHouse::connect()?;
                crate::musicbrainz::init(&db).await?;
                evidence::init(&db).await?;
                if catalog_enabled() {
                    catalog::init(&db).await?;
                }
                if matches!(self, Self::Enable) {
                    evidence::enable(pool, &db).await?;
                    if catalog_enabled() {
                        println!("ClickHouse catalog storage enabled");
                    } else {
                        println!("Hybrid storage enabled");
                    }
                }
            }
            Self::Backfill { batches } => {
                ensure!(evidence::enabled(pool).await?, "run archive enable first");
                println!(
                    "Archived {} observations",
                    evidence::transfer(pool, batches).await?
                );
            }
            Self::Verify => println!(
                "Verified {} observations",
                evidence::verify(pool, false).await?
            ),
            Self::Restore => {
                let count = evidence::verify(pool, true).await?;
                println!("Restored {count} observations");
            }
            Self::Analytics => {
                let text = ClickHouse::connect()?
                    .query(
                        "SELECT * FROM heya_provider_metrics ORDER BY provider,kind FORMAT JSON",
                        &[],
                        vec![],
                    )
                    .await?;
                crate::cli::json(&serde_json::from_str::<Value>(&text)?["data"])?;
            }
            Self::Evidence { entity } => {
                type Key = (
                    String,
                    String,
                    String,
                    Option<Value>,
                    Option<Uuid>,
                    Option<Vec<u8>>,
                );
                let keys:Vec<Key>=sqlx::query_as(
                    "SELECT provider,external,language,CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END,archive_id,archive_sha
                     FROM source_record WHERE entity_id=$1 AND document IS NOT NULL
                     UNION ALL SELECT provider,external,'und',CASE WHEN archive_id IS NULL THEN facts END,archive_id,archive_sha
                     FROM imported_source WHERE entity_id=$1 ORDER BY provider,external,language")
                     .bind(entity).fetch_all(pool).await?;
                let refs: Vec<_> = keys
                    .iter()
                    .filter_map(|row| row.4.zip(row.5.clone()))
                    .collect();
                let mut cold = evidence::documents::<Value>(&refs).await?;
                let mut out = Vec::new();
                for (provider, external, language, local, id, _) in keys {
                    let body = if let Some(id) = id {
                        cold.remove(&id).context("missing evidence")?
                    } else {
                        local.context("missing document")?
                    };
                    out.push(serde_json::json!({"provider":provider,"external":external,"language":language,"body":body}));
                }
                crate::cli::json(&out)?;
            }
            Self::CopyPostgres { restart } => answers::copy(pool, restart).await?,
            Self::CheckPostgres { sample } => answers::check(pool, sample).await?,
            Self::Flush => println!("Delivered {} documents", flush(pool).await?),
            Self::Status => {
                let info=ClickHouse::connect()?.query(
                    "SELECT table,sum(rows) AS physical_rows,sum(bytes_on_disk) AS bytes FROM system.parts WHERE active AND database=currentDatabase()
                     AND table IN ('heya_provider','heya_mb_item','heya_mb_track','heya_mb_link','heya_evidence','heya_movie','heya_anidb_title','heya_catalog_docs','heya_visible','heya_mb_head') GROUP BY table FORMAT JSON", &[],vec![]).await?;
                let (archived,hot):(i64,i64)=sqlx::query_as("SELECT count(*) FILTER(WHERE archive_id IS NOT NULL),count(*) FILTER(WHERE archive_id IS NULL AND state='ready') FROM source_record WHERE entity_id IS NOT NULL AND digest IS NOT NULL")
                    .fetch_one(pool).await?;
                crate::cli::json(
                    &serde_json::json!({"hybrid":evidence::enabled(pool).await?,"archived":archived,"hot":hot,"parts":serde_json::from_str::<Value>(&info)?["data"]}),
                )?;
            }
            Self::Get {
                provider,
                entity,
                normalized,
            } => {
                let data = if normalized {
                    evidence::latest(pool, &provider, entity).await?
                } else {
                    answers::about(pool, &provider, entity)
                        .await?
                        .context("no archived response")?
                };
                print!("{data}");
            }
        }
        Ok(())
    }
}

pub fn capture_enabled() -> bool {
    std::env::var("HEYA_METADATA_ARCHIVE_RAW").as_deref() == Ok("1")
}

// Only successful, identity-checked catalogue documents. Exclude ephemeral
// playback links and credential-bearing fields even inside nested payloads.
fn eligible(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().all(eligible),
        Value::Object(map) => map.iter().all(|(k, v)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "token"
                    | "access_token"
                    | "refresh_token"
                    | "api_key"
                    | "apikey"
                    | "password"
                    | "secret"
                    | "authorization"
                    | "preview"
                    | "previewurl"
                    | "previews"
            ) && eligible(v)
        }),
        Value::String(s) if s.contains("://") => {
            let lower = s.to_ascii_lowercase();
            ![
                "token=",
                "api_key=",
                "apikey=",
                "signature=",
                "x-amz-",
                "hdnea=",
            ]
            .iter()
            .any(|key| lower.contains(key))
        }
        _ => true,
    }
}

/// An answer that carries no token, key or short-lived link.
fn safe(body: &str) -> bool {
    if body.contains('\0') {
        return false;
    }
    if body.trim_start().starts_with('<') {
        let lower = body.to_ascii_lowercase();
        return ![
            "token",
            "apikey",
            "api_key",
            "password",
            "secret",
            "preview",
            "signature=",
        ]
        .iter()
        .any(|key| lower.contains(key));
    }
    serde_json::from_str::<Value>(body).is_ok_and(|v| eligible(&v))
}

pub async fn capture(
    tx: &mut Transaction<'_, Postgres>,
    generation: Uuid,
    raw: &[u8],
) -> Result<()> {
    let Some(body) = std::str::from_utf8(raw).ok().filter(|body| safe(body)) else {
        return Ok(());
    };
    answers::capture(tx, generation, body).await
}

/// Send deferred observations. Saved answers need no delivery.
pub async fn flush(pool: &PgPool) -> Result<i64> {
    evidence::transfer(pool, 10).await
}
