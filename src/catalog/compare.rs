//! Compare composed records with the saved ClickHouse documents, before pages
//! are switched to `compose`.

use std::{collections::BTreeMap, time::Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::compose::compose;
use crate::archive::ClickHouse;

/// Characters of an example value.
const SHOWN: usize = 160;

#[derive(Default)]
struct Kind {
    records: usize,
    equal: usize,
    total_ms: u128,
    slowest_ms: u128,
    slowest: Uuid,
}

struct Difference {
    records: usize,
    example: String,
}

type Differences = BTreeMap<(String, String), Difference>;

#[derive(serde::Deserialize)]
struct Picked {
    kind: String,
    entity_id: Uuid,
    language: String,
}

fn short(value: Option<&Value>) -> String {
    let text = value.map_or_else(|| "(absent)".into(), Value::to_string);
    match text.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The fields of a record. `detail.data` and `evidence` are taken apart, so
/// that a difference names what differs.
fn fields(record: &Value) -> BTreeMap<String, &Value> {
    let mut fields = BTreeMap::new();
    for (name, value) in record.as_object().into_iter().flatten() {
        let (path, parts) = match name.as_str() {
            "detail" => ("detail.data", value["data"].as_object()),
            "evidence" => ("evidence", value.as_object()),
            _ => (name.as_str(), None),
        };
        match parts {
            Some(parts) => {
                for (part, value) in parts {
                    // One evidence row per redirect would fill the report.
                    let part = if part.starts_with("ids.musicbrainz.") {
                        "ids.musicbrainz.*"
                    } else {
                        part
                    };
                    fields.insert(format!("{path}.{part}"), value);
                }
                if name == "detail" {
                    fields.insert("detail.kind".into(), &value["kind"]);
                }
            }
            None => {
                fields.insert(name.clone(), value);
            }
        }
    }
    fields
}

/// What a link is about, to pair a saved link with a composed one.
fn about(link: &Value) -> String {
    match link.get("target") {
        Some(target) => target.to_string(),
        None => link["title"].to_string(),
    }
}

/// The first difference of each field, saved value first.
fn differences(saved: &Value, built: &Value, links: [&Value; 2]) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut differ = |field: String, saved: Option<&Value>, built: Option<&Value>| {
        found
            .entry(field)
            .or_insert_with(|| format!("saved {} | built {}", short(saved), short(built)));
    };
    let (old, new) = (fields(saved), fields(built));
    for name in old.keys().chain(new.keys()) {
        let (a, b) = (old.get(name).copied(), new.get(name).copied());
        if a != b {
            differ(name.clone(), a, b);
        }
    }

    let by_relation = |links: &Value| {
        let mut groups = BTreeMap::<String, Vec<Value>>::new();
        for link in links.as_array().into_iter().flatten() {
            let relation = link["relation"].as_str().unwrap_or_default().to_owned();
            groups.entry(relation).or_default().push(link.clone());
        }
        groups
    };
    let (old, new) = (by_relation(links[0]), by_relation(links[1]));
    for relation in old.keys().chain(new.keys()) {
        let old = old.get(relation).map_or(&[][..], Vec::as_slice);
        let new = new.get(relation).map_or(&[][..], Vec::as_slice);
        let mut unpaired = BTreeMap::<String, Vec<usize>>::new();
        for (i, link) in new.iter().enumerate().rev() {
            unpaired.entry(about(link)).or_default().push(i);
        }
        let mut last = None;
        for link in old {
            let Some(at) = unpaired.get_mut(&about(link)).and_then(Vec::pop) else {
                differ(format!("links.{relation} only saved"), Some(link), None);
                continue;
            };
            if last.is_some_and(|last| at < last) {
                differ(
                    format!("links.{relation} order"),
                    Some(link),
                    new.get(at + 1),
                );
            }
            last = Some(at);
            let other = &new[at];
            let names = [link, other]
                .into_iter()
                .filter_map(Value::as_object)
                .flat_map(|o| o.keys());
            for name in names {
                if link.get(name) != other.get(name) {
                    differ(
                        format!("links.{relation}.{name}"),
                        link.get(name),
                        other.get(name),
                    );
                }
            }
        }
        for &at in unpaired.values().flatten() {
            differ(format!("links.{relation} only built"), None, new.get(at));
        }
    }
    found
}

/// Why the edition of a saved document is not built: the field to report, with
/// the other editions and the sources of the record.
async fn not_built(
    pool: &PgPool,
    conn: &mut PgConnection,
    db: &ClickHouse,
    picked: &Picked,
) -> Result<(String, String)> {
    let id = [picked.entity_id];
    let built: Vec<String> = compose(pool, conn, &id, None)
        .await?
        .into_iter()
        .map(|c| c.record.language)
        .collect();
    let saved: Vec<String> = crate::archive::catalog::stored(db, &id)
        .await?
        .into_iter()
        .map(|row| row.language)
        .filter(|language| *language != picked.language)
        .collect();
    let sources = super::facts::load_sources(conn, &id).await?;
    let why = if picked.language == "und" && built.iter().any(|l| l != "und") {
        "stale und, a localized source came later"
    } else if !built.is_empty() {
        "only other editions are built"
    } else if sources.is_empty() {
        "no saved source"
    } else if sources.iter().all(|s| s.3.facts.detail.is_none()) {
        "no source has detail"
    } else {
        "sources have detail"
    };
    let sources: Vec<String> = sources
        .iter()
        .map(|(_, _, _, s)| {
            let detail = if s.facts.detail.is_some() {
                "detail"
            } else {
                "no detail"
            };
            format!("{} {} {detail}", s.provider, s.language)
        })
        .collect();
    Ok((
        format!("record not built, {why}"),
        format!(
            "edition {}; other saved {saved:?}; built {built:?}; sources {sources:?}",
            picked.language
        ),
    ))
}

/// Build `limit` random records of each kind and compare body and links with
/// the saved documents. Reads only.
pub(crate) async fn build(pool: &PgPool, limit: i64) -> Result<()> {
    ensure!(
        crate::archive::catalog_enabled(),
        "set HEYA_METADATA_CATALOG_STORAGE=clickhouse"
    );
    let db = ClickHouse::connect()?;
    let sample = db
        .query(
            &format!(
                "SELECT kind,entity_id,language FROM heya_catalog WHERE deleted=0
                 ORDER BY rand() LIMIT {limit} BY kind FORMAT JSONEachRow"
            ),
            &[],
            vec![],
        )
        .await?;
    let mut sample = sample
        .lines()
        .map(serde_json::from_str::<Picked>)
        .collect::<Result<Vec<_>, _>>()?;
    sample.sort_by(|a, b| (&a.kind, a.entity_id).cmp(&(&b.kind, b.entity_id)));
    let ids: Vec<Uuid> = sample.iter().map(|p| p.entity_id).collect();
    let unsaved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
           SELECT source_key FROM source_record
             WHERE entity_id=ANY($1) AND document IS NOT NULL AND provider<>'musicbrainz'
           UNION ALL SELECT source_key FROM imported_source
             WHERE entity_id=ANY($1) AND provider<>'musicbrainz') s
         WHERE NOT EXISTS (SELECT FROM fact f WHERE f.source=s.source_key)",
    )
    .bind(&ids)
    .fetch_one(pool)
    .await?;
    if unsaved > 0 {
        println!("{unsaved} sources of these records have no saved facts: run fill-facts");
    }

    let mut kinds = BTreeMap::<String, Kind>::new();
    let mut differences_by = Differences::new();
    let mut conn = pool.acquire().await?;
    for picked in &sample {
        let saved = crate::archive::catalog::stored(&db, &[picked.entity_id])
            .await?
            .into_iter()
            .find(|row| row.language == picked.language)
            .context("saved document disappeared")?;
        let started = Instant::now();
        let composed = compose(pool, &mut conn, &[picked.entity_id], Some(&picked.language)).await;
        let ms = started.elapsed().as_millis();
        let kind = kinds.entry(picked.kind.clone()).or_default();
        kind.records += 1;
        kind.total_ms += ms;
        if ms >= kind.slowest_ms {
            kind.slowest_ms = ms;
            kind.slowest = picked.entity_id;
        }
        let found = match composed {
            Ok(composed) => match composed
                .into_iter()
                .find(|c| c.record.language == picked.language)
            {
                Some(built) => {
                    let mut found = differences(
                        &serde_json::from_str(&saved.body)?,
                        &serde_json::to_value(&built.record)?,
                        [
                            &serde_json::from_str(&saved.links)?,
                            &serde_json::to_value(&built.links)?,
                        ],
                    );
                    let localized: Value = serde_json::from_str(&saved.localized)?;
                    let tags = localized
                        .as_object()
                        .into_iter()
                        .chain(built.localized.as_object())
                        .flat_map(|o| o.keys());
                    for tag in tags {
                        let (old, new) = (localized.get(tag), built.localized.get(tag));
                        if old != new {
                            found.entry("localized".to_owned()).or_insert_with(|| {
                                format!("{tag}: saved {} | built {}", short(old), short(new))
                            });
                        }
                    }
                    found
                }
                None => BTreeMap::from([not_built(pool, &mut conn, &db, picked).await?]),
            },
            Err(error) => BTreeMap::from([("error".to_owned(), format!("{error:#}"))]),
        };
        if found.is_empty() {
            kind.equal += 1;
        }
        for (field, example) in found {
            differences_by
                .entry((picked.kind.clone(), field))
                .or_insert_with(|| Difference {
                    records: 0,
                    example: format!("{} {}: {example}", picked.entity_id, picked.language),
                })
                .records += 1;
        }
    }

    for (name, kind) in &kinds {
        println!(
            "{}",
            json!({"kind": name, "records": kind.records, "equal": kind.equal,
                "average_ms": kind.total_ms / kind.records.max(1) as u128,
                "slowest_ms": kind.slowest_ms, "slowest": kind.slowest})
        );
    }
    for ((kind, field), difference) in &differences_by {
        println!(
            "{kind} · {field} · {} · {}",
            difference.records, difference.example
        );
    }
    Ok(())
}
