//! Hybrid provider storage. PostgreSQL owns publication and the pointer to
//! each verified observation. ClickHouse owns full historical evidence.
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
    /// Queue a bounded sample of existing, normalized observations.
    Sample {
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },
    /// Deliver up to 1000 queued documents.
    Flush,
    /// Report pending documents and compressed storage.
    Status,
    /// Read the newest archived response for a provider and Heya entity.
    Get {
        provider: String,
        entity: Uuid,
        #[arg(long)]
        normalized: bool,
    },
}

const CREATE:&str="CREATE TABLE IF NOT EXISTS heya_provider
    (seq UInt64,provider LowCardinality(String),kind LowCardinality(String),external String,
    language LowCardinality(String),entity_id UUID,observed String,representation LowCardinality(String),
    body String CODEC(ZSTD(5))) ENGINE=ReplacingMergeTree(seq)
    ORDER BY (provider,entity_id,kind,external,language,representation)";

impl Command {
    pub async fn run(self, pool: &PgPool) -> Result<()> {
        match self {
            Self::Init | Self::Enable => {
                let db = ClickHouse::connect()?;
                db.execute(CREATE, vec![]).await?;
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
            Self::Sample { limit } => {
                let mut tx = pool.begin().await?;
                lock(&mut tx).await?;
                let count=sqlx::query("WITH ranked AS (
                    SELECT provider,kind,external,language,entity_id,checked_at,document,
                      row_number() OVER (PARTITION BY provider ORDER BY checked_at DESC,generation) n
                    FROM source_record WHERE state='ready' AND entity_id IS NOT NULL AND document IS NOT NULL AND archive_id IS NULL)
                    INSERT INTO archive_pending(provider,kind,external,language,entity_id,observed,representation,body)
                    SELECT provider,kind,external,language,entity_id,coalesce(checked_at,now()),'normalized',document::text
                    FROM ranked ORDER BY n,provider LIMIT $1")
                    .bind(limit).execute(&mut *tx).await?.rows_affected();
                ensure!(capacity(&mut tx, 0, 0).await?, "archive buffer full");
                tx.commit().await?;
                println!("Queued {count} normalized documents");
            }
            Self::Flush => println!("Delivered {} documents", flush(pool).await?),
            Self::Status => {
                let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM archive_pending")
                    .fetch_one(pool)
                    .await?;
                let info=ClickHouse::connect()?.query(
                    "SELECT table,sum(rows) AS physical_rows,sum(bytes_on_disk) AS bytes FROM system.parts WHERE active AND database=currentDatabase()
                     AND table IN ('heya_provider','heya_mb_item','heya_mb_track','heya_mb_link','heya_evidence','heya_movie','heya_anidb_title','heya_catalog_docs','heya_visible','heya_mb_head') GROUP BY table FORMAT JSON", &[],vec![]).await?;
                let (archived,hot):(i64,i64)=sqlx::query_as("SELECT count(*) FILTER(WHERE archive_id IS NOT NULL),count(*) FILTER(WHERE archive_id IS NULL AND state='ready') FROM source_record WHERE entity_id IS NOT NULL AND digest IS NOT NULL")
                    .fetch_one(pool).await?;
                crate::cli::json(
                    &serde_json::json!({"hybrid":evidence::enabled(pool).await?,"archived":archived,"hot":hot,"pending":pending,"parts":serde_json::from_str::<Value>(&info)?["data"]}),
                )?;
            }
            Self::Get {
                provider,
                entity,
                normalized,
            } => {
                if normalized && catalog_enabled() {
                    print!("{}", evidence::latest(pool, &provider, entity).await?);
                    return Ok(());
                }
                let representation = if normalized { "normalized" } else { "upstream" };
                let data=ClickHouse::connect()?.query(
                    "SELECT body FROM heya_provider FINAL WHERE entity_id={id:UUID} AND provider={provider:String}
                     AND representation={format:String} ORDER BY seq DESC LIMIT 1 FORMAT RawBLOB",
                    &[("id",&entity.to_string()),("provider",&provider),("format",representation)],vec![]).await?;
                ensure!(!data.is_empty(), "no archived response");
                print!("{data}");
            }
        }
        Ok(())
    }
}

async fn lock(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(18293431,2)")
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn capacity(tx: &mut Transaction<'_, Postgres>, rows: i64, bytes: i64) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT count(*)+$1<=10000 AND coalesce(sum(octet_length(body)),0)+$2<=268435456 FROM archive_pending")
        .bind(rows).bind(bytes).fetch_one(&mut **tx).await?)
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

pub async fn capture(
    tx: &mut Transaction<'_, Postgres>,
    generation: Uuid,
    raw: &[u8],
) -> Result<()> {
    let Some(body) = std::str::from_utf8(raw).ok() else {
        return Ok(());
    };
    let xml = body.trim_start().starts_with('<');
    if body.contains('\0')
        || if xml {
            let lower = body.to_ascii_lowercase();
            [
                "token",
                "apikey",
                "api_key",
                "password",
                "secret",
                "preview",
                "signature=",
            ]
            .iter()
            .any(|key| lower.contains(key))
        } else {
            !serde_json::from_slice::<Value>(raw).is_ok_and(|v| eligible(&v))
        }
    {
        return Ok(());
    }
    if catalog_enabled() {
        // The raw response goes straight to the archive. Only its sequence
        // is allocated in PostgreSQL, alongside the provider receipt.
        let row:Option<Value>=sqlx::query_scalar(
            "SELECT jsonb_build_object('seq',nextval(pg_get_serial_sequence('archive_pending','seq')),
                    'provider',provider,'kind',kind,'external',external,'language',language,
                    'entity_id',entity_id,'observed',checked_at,'representation','upstream')
             FROM source_record WHERE generation=$1 AND entity_id IS NOT NULL AND state='ready'
             AND provider NOT IN ('acoustid','youtube','lrclib') AND kind NOT IN ('album_preview','track_video')")
            .bind(generation).fetch_optional(&mut **tx).await?;
        if let Some(mut item) = row {
            item["body"] = Value::String(body.to_owned());
            ClickHouse::connect()?
                .execute(
                    "INSERT INTO heya_provider FORMAT JSONEachRow",
                    serde_json::to_vec(&item)?,
                )
                .await?;
        }
        return Ok(());
    }
    lock(tx).await?;
    if !capacity(tx, 1, raw.len() as i64).await? {
        tracing::warn!("archive buffer full, skipping raw capture");
        return Ok(());
    }
    sqlx::query("INSERT INTO archive_pending(provider,kind,external,language,entity_id,representation,body)
        SELECT provider,kind,external,language,entity_id,'upstream',$2 FROM source_record
        WHERE generation=$1 AND entity_id IS NOT NULL AND state='ready' AND provider NOT IN ('acoustid','youtube','lrclib')
        AND kind NOT IN ('album_preview','track_video')")
        .bind(generation).bind(body).execute(&mut **tx).await?;
    Ok(())
}

pub async fn flush(pool: &PgPool) -> Result<i64> {
    let db = ClickHouse::connect()?;
    let mut conn = pool.acquire().await?.detach();
    ensure!(
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(18293431,3)")
            .fetch_one(&mut conn)
            .await?,
        "another delivery is active"
    );
    let mut count = 0;
    for _ in 0..10 {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "WITH batch AS (SELECT seq,sum(octet_length(body)) OVER(ORDER BY seq) bytes
             FROM (SELECT seq,body FROM archive_pending ORDER BY seq LIMIT 100) q)
             SELECT a.seq,row_to_json(a)::text FROM archive_pending a JOIN batch b USING(seq)
             WHERE b.bytes<=16777216 OR b.seq=(SELECT min(seq) FROM batch) ORDER BY a.seq",
        )
        .fetch_all(&mut conn)
        .await?;
        if rows.is_empty() {
            break;
        }
        let mut data = Vec::new();
        let mut ids = Vec::new();
        for (id, line) in rows {
            ids.push(id);
            data.extend_from_slice(line.as_bytes());
            data.push(b'\n');
        }
        db.execute("INSERT INTO heya_provider FORMAT JSONEachRow", data)
            .await
            .context("write provider batch")?;
        sqlx::query("DELETE FROM archive_pending WHERE seq=ANY($1)")
            .bind(&ids)
            .execute(&mut conn)
            .await?;
        count += ids.len() as i64;
    }
    drop(conn);
    Ok(count + evidence::transfer(pool, 10).await?)
}
