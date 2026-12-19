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
        let state = Manifest::load(&db).await?;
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
                    "SELECT DISTINCT kind FROM heya_musicbrainz WHERE kind IN ({names})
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

    pub async fn get(&self, kind: &str, id: Uuid) -> Result<Option<Value>> {
        let text = self
            .db
            .query_with_limit(
                &format!(
                    "SELECT body FROM heya_musicbrainz
            WHERE kind={{kind:String}} AND mbid={{id:UUID}} AND batch IN ({})
            ORDER BY sequence DESC LIMIT 1 FORMAT RawBLOB",
                    self.batches
                ),
                &[("kind", kind), ("id", &id.to_string())],
                vec![],
                super::archive::clickhouse_row_limit(kind),
            )
            .await?;
        if text.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&text)?;
        ensure!(value["id"] == id.to_string(), "mirror identity mismatch");
        Ok(Some(value))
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
        let keys = self.db.query(
            &format!("SELECT count() OVER (),mbid {current}
                      ORDER BY nullIf(date,'') DESC NULLS LAST,mbid
                      {page} SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow"),
            &[("id", &id.to_string())], vec![]
        ).await?;
        let keys: Vec<(i64, Uuid)> = keys
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        let Some(&(total, _)) = keys.first() else {
            return Ok(Vec::new());
        };
        // The directory and compilation credit only display title, type and
        // date. Translated aliases are used when matching real artist albums.
        let aliases = match relation {
            Relation::Groups if id != crate::catalog::music::VARIOUS_ARTISTS && limit.is_some() => {
                ",argMax(JSONExtractRaw(body,'aliases'),sequence)"
            }
            _ => "",
        };
        let mut rows = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(2048) {
            let selected = ids(chunk.iter().map(|(_, key)| *key));
            let text = self
                .db
                .query(
                    &format!(
                        "SELECT argMax(summary,sequence){aliases} FROM heya_musicbrainz
                     WHERE kind='{kind}' AND mbid IN ({selected}) AND batch IN ({})
                     GROUP BY mbid ORDER BY nullIf(argMax(date,sequence),'') DESC NULLS LAST,mbid
                     FORMAT TabSeparatedRaw",
                        self.batches
                    ),
                    &[],
                    vec![],
                )
                .await?;
            for line in text.lines() {
                let (summary, aliases) = line.split_once('\t').unwrap_or((line, ""));
                let mut row: Value = serde_json::from_str(summary)?;
                if !aliases.is_empty() && aliases != "[]" && aliases != "null" {
                    row["aliases"] = serde_json::from_str(aliases)?;
                }
                rows.push((total, row));
            }
        }
        Ok(rows)
    }

    pub async fn stats(&self) -> Result<Value> {
        let data = self
            .db
            .query(
                &format!(
                    "SELECT kind,count() AS records,sum(bytes) AS raw_bytes FROM (
            SELECT kind,mbid,argMax(raw_bytes,sequence) AS bytes FROM heya_musicbrainz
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
        let bytes=self.db.query("SELECT sum(bytes_on_disk) FROM system.parts WHERE active AND database=currentDatabase() AND table='heya_musicbrainz'",&[],vec![]).await?;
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
        let keys = ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        let response = self
            .db
            .query(
                &format!(
                    "SELECT argMax(body,sequence) FROM heya_musicbrainz WHERE kind='artist'
            AND mbid IN ({keys}) AND batch IN ({}) GROUP BY mbid FORMAT TabSeparatedRaw",
                    self.batches
                ),
                &[],
                vec![],
            )
            .await?;
        response
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }
}
