//! ClickHouse holds the documents and the publication manifest. A PostgreSQL
//! advisory lock serializes writers, but readers never need it. Failed writes
//! stay outside the active manifest and are eligible for pruning after a day.
use super::{columnar::Mirror, store::Checkpoint};
use crate::archive::ClickHouse;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) fn enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_STORAGE").map_or_else(
        |_| crate::archive::catalog_enabled(),
        |value| value == "clickhouse",
    )
}

pub(crate) async fn init(db: &ClickHouse) -> Result<()> {
    db.execute(include_str!("../archive/musicbrainz.sql"), vec![])
        .await?;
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

/// Log what the copy holds and which hourly updates it misses.
pub(super) async fn report(db: &ClickHouse) -> Result<()> {
    let state = Manifest::load(db).await?;
    if let Some(checkpoint) = &state.checkpoint {
        // MusicBrainz publishes no file for a type without changes that hour.
        let mut missing = BTreeMap::<&str, usize>::new();
        for kind in state.gaps.values().flatten() {
            *missing.entry(kind).or_default() += 1;
        }
        tracing::info!(
            kinds = checkpoint.kinds.join(","),
            snapshot = checkpoint.snapshot,
            sequence = checkpoint.sequence,
            batches = state.batches.len(),
            retired = state.retired.len(),
            missing = ?missing,
            "MusicBrainz copy"
        );
    }
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Manifest {
    pub async fn load(db: &ClickHouse) -> Result<Self> {
        let doc = db.query("SELECT manifest FROM heya_mb_head WHERE id=1 ORDER BY version DESC LIMIT 1 FORMAT RawBLOB",&[],vec![]).await?;
        if doc.is_empty() {
            return Ok(Self::default());
        }
        Ok(serde_json::from_str(&doc)?)
    }

    pub async fn save(&mut self, db: &ClickHouse) -> Result<()> {
        self.version += 1;
        db.execute(
            "INSERT INTO heya_mb_head FORMAT JSONEachRow",
            serde_json::to_vec(
                &json!({"id":1,"version":self.version,"manifest":serde_json::to_string(self)?}),
            )?,
        )
        .await
    }

    pub async fn verify(&self, db: &ClickHouse) -> Result<()> {
        if self.batches.is_empty() {
            return Ok(());
        }
        let ids = super::columnar::ids(self.batches.iter().map(|b| b.id));
        let text=db.query(&format!("SELECT batch,count() FROM heya_musicbrainz WHERE batch IN ({ids}) GROUP BY batch FORMAT TabSeparated"),&[],vec![]).await?;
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
        let observed = db
            .query(
                "SELECT sum(n),count(),min(lo),max(hi) FROM (
            SELECT kind,mbid,count() AS n,min(sequence) AS lo,max(sequence) AS hi
            FROM heya_musicbrainz WHERE batch={id:UUID} GROUP BY kind,mbid)
            SETTINGS optimize_aggregation_in_order=1,max_threads=2 FORMAT TabSeparated",
                &[("id", &batch.id.to_string())],
                vec![],
            )
            .await?;
        let count = batch.records;
        ensure!(
            count > 0 && observed.trim() == format!("{count}\t{count}\t{n}\t{n}"),
            "incomplete batch, duplicate identity or inconsistent sequence"
        );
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
            "Committed {n} · {count} written to ClickHouse · {} missing",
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
    let gaps = state.gaps.iter().flat_map(|(n, kinds)| {
        kinds
            .iter()
            .map(move |kind| json!({"sequence":n,"kind":kind}))
    });
    report["gaps"] = json!(state.gaps.values().map(Vec::len).sum::<usize>());
    report["first_gaps"] = Value::Array(gaps.take(20).collect());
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
        db.execute(&format!("ALTER TABLE heya_musicbrainz DELETE WHERE batch IN ({ids}) SETTINGS mutations_sync=1"),vec![]).await?;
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
    count: u64,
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
            count: 0,
        })
    }
    pub async fn add(&mut self, path: &std::path::Path, kind: &str) -> Result<i64> {
        if self.count == 0 {
            self.manifest.retired.insert(self.id, now());
            self.manifest.save(&self.db).await?;
        }
        let (n, count) = super::archive::stream(&self.db, self.id, path, kind).await?;
        self.count += count;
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
            records: self.count,
            delta: kinds.is_none(),
        };
        self.manifest
            .publish(&self.db, batch, kinds, missing, extend)
            .await?;
        self.id = Uuid::new_v4();
        self.count = 0;
        Ok(())
    }
}
