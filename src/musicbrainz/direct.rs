//! ClickHouse holds the documents and the publication manifest. A PostgreSQL
//! advisory lock serializes writers, but readers never need it. Failed writes
//! stay outside the active manifest and are eligible for pruning after a day.
use super::{columnar::Mirror, store::Checkpoint, stream::Seen};
use crate::archive::ClickHouse;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

pub(crate) fn enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_STORAGE").map_or_else(
        |_| crate::archive::catalog_enabled(),
        |value| value == "clickhouse",
    )
}

/// The first copy kept JSON documents and used row 1.
const HEAD: u8 = 2;

pub(crate) async fn init(db: &ClickHouse) -> Result<()> {
    crate::archive::migrate::run(db).await?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS heya_mb_head
        (id UInt8, version UInt64, manifest String CODEC(ZSTD(5)))
        ENGINE=ReplacingMergeTree(version) ORDER BY id",
        vec![],
    )
    .await
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Batch {
    pub id: Uuid,
    pub sequence: i64,
    pub records: u64,
    #[serde(default)]
    pub tracks: u64,
    #[serde(default)]
    pub links: u64,
    pub delta: bool,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u64,
    pub checkpoint: Option<Checkpoint>,
    pub batches: Vec<Batch>,
    pub gaps: BTreeMap<i64, Vec<String>>,
    retired: BTreeMap<Uuid, u64>,
    #[serde(default)]
    pub inventory: String,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Manifest {
    pub async fn load(db: &ClickHouse) -> Result<Self> {
        Self::parse(&Self::stored(db).await?)
    }

    /// For readers, which asked many times a second. A manifest a moment old
    /// still names whole batches, and those stay a day after they are retired.
    pub(super) async fn recent(db: &ClickHouse) -> Result<Self> {
        static RECENT: tokio::sync::Mutex<Option<(std::time::Instant, String)>> =
            tokio::sync::Mutex::const_new(None);
        let mut recent = RECENT.lock().await;
        if let Some((read, doc)) = recent.as_ref()
            && read.elapsed() < std::time::Duration::from_secs(2)
        {
            return Self::parse(doc);
        }
        let read = std::time::Instant::now();
        let doc = Self::stored(db).await?;
        let manifest = Self::parse(&doc)?;
        *recent = Some((read, doc));
        Ok(manifest)
    }

    async fn stored(db: &ClickHouse) -> Result<String> {
        db.query(&format!("SELECT manifest FROM heya_mb_head WHERE id={HEAD} ORDER BY version DESC LIMIT 1 FORMAT RawBLOB"),&[],vec![]).await
    }

    fn parse(doc: &str) -> Result<Self> {
        if doc.is_empty() {
            return Ok(Self::default());
        }
        Ok(serde_json::from_str(doc)?)
    }

    pub async fn save(&mut self, db: &ClickHouse) -> Result<()> {
        self.version += 1;
        db.execute(
            "INSERT INTO heya_mb_head FORMAT JSONEachRow",
            serde_json::to_vec(
                &json!({"id":HEAD,"version":self.version,"manifest":serde_json::to_string(self)?}),
            )?,
        )
        .await
    }

    pub async fn verify(&self, db: &ClickHouse) -> Result<()> {
        if self.batches.is_empty() {
            return Ok(());
        }
        let ids = super::columnar::ids(self.batches.iter().map(|b| b.id));
        let text=db.query(&format!("SELECT batch,count() FROM heya_mb_item WHERE batch IN ({ids}) GROUP BY batch FORMAT TabSeparated"),&[],vec![]).await?;
        let mut found = BTreeMap::new();
        for row in text.lines() {
            let (id, count) = row.split_once('\t').context("invalid batch count")?;
            found.insert(Uuid::parse_str(id)?, count.parse::<u64>()?);
        }
        ensure!(
            self.batches
                .iter()
                .all(|b| found.get(&b.id) == Some(&b.records)),
            "incomplete ClickHouse mirror"
        );
        Ok(())
    }

    pub async fn publish(
        &mut self,
        db: &ClickHouse,
        batch: Batch,
        kinds: Option<&[String]>,
        missing: &[String],
        extend: bool,
    ) -> Result<()> {
        let n = batch.sequence;
        let id = batch.id.to_string();
        for (table, count) in [
            ("heya_mb_item", batch.records),
            ("heya_mb_track", batch.tracks),
            ("heya_mb_link", batch.links),
        ] {
            let found = db
                .query(
                    &format!(
                        "SELECT count(),min(sequence),max(sequence) FROM {table}
                         WHERE batch={{id:UUID}} FORMAT TabSeparated"
                    ),
                    &[("id", &id)],
                    vec![],
                )
                .await?;
            ensure!(
                found.trim() == format!("{count}\t{n}\t{n}") || count == 0,
                "{table} should have {count} rows at {n}, found {}",
                found.trim().replace('\t', " ")
            );
        }
        let count = batch.records;
        ensure!(count > 0, "empty batch");
        if let Some(kinds) = kinds {
            if !extend {
                self.batches.retain(|b| {
                    if b.sequence > n {
                        return true;
                    }
                    self.retired.insert(b.id, now());
                    false
                });
            }
            self.gaps.retain(|seq, _| *seq > n);
            let sequence = self.checkpoint.as_ref().map_or(n, |c| c.sequence.max(n));
            self.checkpoint = Some(Checkpoint {
                kinds: kinds.to_vec(),
                sequence,
                snapshot: n,
            });
        } else {
            let c = self.checkpoint.as_mut().context("missing checkpoint")?;
            c.sequence = c.sequence.max(n);
            self.gaps.remove(&n);
            if !missing.is_empty() {
                self.gaps.insert(n, missing.to_vec());
            }
        }
        self.batches.push(batch);
        self.save(db).await?;
        eprintln!(
            "Committed {n} · {count} written to ClickHouse · {} types omitted",
            missing.len()
        );
        Ok(())
    }
}

pub(super) async fn status() -> Result<()> {
    let db = ClickHouse::connect()?;
    let state = Manifest::load(&db).await?;
    let Some(checkpoint) = &state.checkpoint else {
        return crate::cli::json(&json!({"checkpoint":null}));
    };
    let mirror = Mirror::from_manifest(db, &state)?;
    let mut report = mirror.stats().await?;
    report["checkpoint"] = json!(checkpoint);
    let omissions = state
        .gaps
        .iter()
        .flat_map(|(n, kinds)| kinds.iter().map(move |kind| (*n, kind.as_str())));
    super::store::report_omissions(&mut report, checkpoint.sequence, omissions);
    crate::cli::json(&report)
}

pub(super) async fn prune() -> Result<()> {
    let db = ClickHouse::connect()?;
    let mut state = Manifest::load(&db).await?;
    state.verify(&db).await?;
    ensure!(!state.batches.is_empty(), "no published ClickHouse mirror");
    let retired = state
        .retired
        .iter()
        .filter(|(_, t)| now().saturating_sub(**t) > 86400)
        .map(|(id, _)| *id)
        .take(500)
        .collect::<Vec<_>>();
    if !retired.is_empty() {
        let ids = super::columnar::ids(retired.iter().copied());
        for table in ["heya_mb_item", "heya_mb_track", "heya_mb_link"] {
            db.execute(
                &format!("ALTER TABLE {table} DELETE WHERE batch IN ({ids})"),
                vec![],
            )
            .await?;
        }
        for id in &retired {
            state.retired.remove(id);
        }
        state.save(&db).await?;
    }
    println!("Pruned {} superseded batches", retired.len());
    Ok(())
}

// One writer session per command. Leave only a tiny, dated reference to
// uncommitted batches so an interrupted upload is invisible and reclaimable.
pub(super) struct Upload {
    db: ClickHouse,
    pub manifest: Manifest,
    id: Uuid,
    counts: [u64; 3],
    seen: Arc<Seen>,
}

impl Upload {
    pub async fn start() -> Result<Self> {
        let db = ClickHouse::connect()?;
        let manifest = Manifest::load(&db).await?;
        manifest.verify(&db).await?;
        Ok(Self {
            db,
            manifest,
            id: Uuid::new_v4(),
            counts: [0; 3],
            seen: Arc::default(),
        })
    }
    pub async fn add(&mut self, path: &std::path::Path, kind: &str) -> Result<i64> {
        if self.counts[0] == 0 {
            self.manifest.retired.insert(self.id, now());
            self.manifest.save(&self.db).await?;
        }
        let (n, counts) = super::archive::stream(self.id, path, kind, &self.seen).await?;
        for (total, count) in self.counts.iter_mut().zip(counts) {
            *total += count;
        }
        Ok(n)
    }
    pub async fn finish(
        &mut self,
        n: i64,
        kinds: Option<&[String]>,
        missing: &[String],
        extend: bool,
    ) -> Result<()> {
        self.manifest.retired.remove(&self.id);
        let batch = Batch {
            id: self.id,
            sequence: n,
            records: self.counts[0],
            tracks: self.counts[1],
            links: self.counts[2],
            delta: kinds.is_none(),
        };
        self.manifest
            .publish(&self.db, batch, kinds, missing, extend)
            .await?;
        self.id = Uuid::new_v4();
        self.counts = [0; 3];
        Ok(())
    }
}
