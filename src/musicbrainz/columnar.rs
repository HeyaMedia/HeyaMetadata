//! Read only batches published together in the ClickHouse manifest.
use super::{
    direct::{self, Manifest},
    store::Relation,
};
use crate::archive::ClickHouse;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use uuid::Uuid;

pub(super) fn ids(items: impl Iterator<Item = Uuid>) -> String {
    items
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) struct Mirror {
    pub(crate) version: u64,
    pub(super) db: ClickHouse,
    pub(super) batches: String,
    pub(super) deltas: String,
    kinds: Vec<String>,
}

impl Mirror {
    pub(super) fn from_manifest(db: ClickHouse, state: &Manifest) -> Result<Self> {
        let kinds = state
            .checkpoint
            .as_ref()
            .context("no published ClickHouse mirror")?
            .kinds
            .clone();
        ensure!(!state.batches.is_empty(), "empty publication manifest");
        Ok(Self {
            version: state.version,
            db,
            kinds,
            batches: ids(state.batches.iter().map(|b| b.id)),
            deltas: ids(state.batches.iter().filter(|b| b.delta).map(|b| b.id)),
        })
    }

    /// Only this batch, published or not.
    pub(super) fn single(db: ClickHouse, batch: Uuid) -> Self {
        Self {
            version: 0,
            db,
            batches: format!("'{batch}'"),
            deltas: String::new(),
            kinds: super::TYPES.iter().map(|kind| kind.to_string()).collect(),
        }
    }

    pub(super) async fn remove(&self) -> Result<()> {
        for table in ["heya_mb_item", "heya_mb_track", "heya_mb_link"] {
            self.db
                .execute(
                    &format!("DELETE FROM {table} WHERE batch IN ({})", self.batches),
                    vec![],
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) fn has(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| k == kind)
    }

    pub(crate) async fn published() -> Result<Option<Self>> {
        if !super::read_enabled() {
            return Ok(None);
        }
        Self::if_enabled().await
    }

    pub(super) async fn if_enabled() -> Result<Option<Self>> {
        if !direct::enabled() {
            return Ok(None);
        }
        let db = ClickHouse::connect()?;
        let state = Manifest::recent(&db).await?;
        if state.checkpoint.is_none() {
            return Ok(None);
        }
        Ok(Some(Self::from_manifest(db, &state)?))
    }

    pub(super) fn published_kinds(&self) -> String {
        self.kinds
            .iter()
            .filter(|k| super::TYPES.contains(&k.as_str()))
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Resolve an unmaterialized catalogue address against published keys.
    pub(crate) async fn kind(&self, id: Uuid) -> Result<Option<String>> {
        let names = self.published_kinds();
        if names.is_empty() {
            return Ok(None);
        }
        let result = self
            .db
            .query(
                &format!(
                    "SELECT DISTINCT kind FROM heya_mb_item WHERE kind IN ({names})
                AND mbid={{id:UUID}} AND batch IN ({}) LIMIT 2 FORMAT TSV",
                    self.batches
                ),
                &[("id", &id.to_string())],
                vec![],
            )
            .await?;
        let mut rows = result.lines();
        let first = rows.next().map(str::to_owned);
        Ok(first.filter(|_| rows.next().is_none()))
    }

    // Filter the relationship *after* selecting its newest version. An old
    // credit must disappear as soon as its replacement is published.
    pub async fn list(
        &self,
        id: Uuid,
        relation: Relation,
        limit: Option<i64>,
        offset: i64,
    ) -> Result<Vec<(i64, Value)>> {
        let kind = relation.kind();
        let filter = match relation {
            Relation::Groups => "has(credits,{id:UUID})",
            Relation::Releases => "album_group={id:UUID}",
        };
        let page = limit
            .map(|n| format!("LIMIT {n} OFFSET {offset}"))
            .unwrap_or_default();
        // Sort narrow keys first. Aggregating every summary and full JSON
        // document before LIMIT exhausted memory on compilation credits.
        let current = self.current_kind(filter, &format!("'{kind}'"));
        let keys = self.answer(
            &format!("SELECT count() OVER (),mbid {current}
                      ORDER BY nullIf(date,'') DESC NULLS LAST,mbid
                      {page} SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow"),
            &[("id", &id.to_string())], 128 << 20
        ).await?;
        let keys: Vec<(i64, Uuid)> = keys
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        let Some(&(total, _)) = keys.first() else {
            return Ok(Vec::new());
        };
        let wanted: Vec<Uuid> = keys.iter().map(|(_, id)| *id).collect();
        let items = self.items(kind, &wanted).await?;
        let rows = wanted
            .iter()
            .filter_map(|id| items.get(id))
            .map(|row| (total, super::record::summary(kind, row)))
            .collect();
        Ok(rows)
    }

    pub async fn stats(&self) -> Result<Value> {
        let data = self
            .db
            .query(
                &format!(
                    "SELECT kind,count() AS records,sum(bytes) AS raw_bytes FROM (
            SELECT kind,mbid,argMax(raw_bytes,sequence) AS bytes FROM heya_mb_item
            WHERE batch IN ({}) GROUP BY kind,mbid) GROUP BY kind ORDER BY kind
            SETTINGS optimize_aggregation_in_order=1,max_threads=2,output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow",
                    self.batches
                ),
                &[],
                vec![],
            )
            .await?;
        let rows = data
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        let bytes=self.db.query("SELECT sum(bytes_on_disk) FROM system.parts WHERE active AND database=currentDatabase() AND table LIKE 'heya_mb_%'",&[],vec![]).await?;
        ensure!(
            !rows.is_empty(),
            "published MusicBrainz batches unavailable"
        );
        Ok(
            serde_json::json!({"storage":"clickhouse","storage_bytes":bytes.trim().parse::<i64>().context("storage size")?,"types":rows}),
        )
    }
}

impl Mirror {
    pub(super) async fn artists(&self, ids: &[Uuid]) -> Result<Vec<Value>> {
        Ok(self.records("artist", ids).await?.into_values().collect())
    }
}
