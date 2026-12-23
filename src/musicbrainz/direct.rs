//! The ClickHouse copy and its publication manifest, which `load-postgres` and
//! `compare-postgres` read. Nothing writes it.
use super::store::Checkpoint;
use crate::archive::ClickHouse;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) fn enabled() -> bool {
    std::env::var("HEYA_METADATA_MUSICBRAINZ_STORAGE").map_or_else(
        |_| crate::archive::catalog_enabled(),
        |value| value == "clickhouse",
    )
}

/// The first copy kept JSON documents and used row 1.
const HEAD: u8 = 2;

/// The ClickHouse tables of the catalogue.
pub(crate) async fn init(db: &ClickHouse) -> Result<()> {
    crate::archive::migrate::run(db).await
}

#[derive(Deserialize)]
pub(super) struct Batch {
    pub id: Uuid,
    pub records: u64,
}
#[derive(Default, Deserialize)]
pub(super) struct Manifest {
    pub checkpoint: Option<Checkpoint>,
    pub batches: Vec<Batch>,
    pub gaps: BTreeMap<i64, Vec<String>>,
}

impl Manifest {
    pub async fn load(db: &ClickHouse) -> Result<Self> {
        Self::parse(&Self::stored(db).await?)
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
}
