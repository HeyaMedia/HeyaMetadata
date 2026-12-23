//! Compare the `mb` tables with the ClickHouse mirror: how many records each
//! kind has, and whole documents of random records, field by field.
use super::{TYPES, columnar::Archived, direct::Manifest, pg};
use crate::archive::ClickHouse;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use uuid::Uuid;

type Report = BTreeMap<String, (u64, String)>;

fn differ(path: &str, clickhouse: &Value, postgres: &Value, at: Uuid, out: &mut Report) {
    match (clickhouse, postgres) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                let path = format!("{path}.{key}");
                match (a.get(key), b.get(key)) {
                    (Some(a), Some(b)) => differ(&path, a, b, at, out),
                    (a, _) => {
                        let side = if a.is_some() {
                            "PostgreSQL"
                        } else {
                            "ClickHouse"
                        };
                        note(format!("{path} absent from {side}"), Value::Null, at, out);
                    }
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                note(format!("{path} length"), json!([a.len(), b.len()]), at, out);
            }
            for (a, b) in a.iter().zip(b) {
                differ(&format!("{path}[]"), a, b, at, out);
            }
        }
        (Value::Number(a), Value::Number(b))
            if a.as_f64()
                .zip(b.as_f64())
                .is_some_and(|(a, b)| (a - b).abs() < 1e-4) => {}
        (a, b) if a == b => {}
        (a, b) => note(format!("{path} differs"), json!([a, b]), at, out),
    }
}

fn note(what: String, values: Value, at: Uuid, out: &mut Report) {
    let entry = out.entry(what).or_insert_with(|| {
        let shown: String = values.to_string().chars().take(200).collect();
        (0, format!("{at} {shown}"))
    });
    entry.0 += 1;
}

/// The releases of a recording are a set. Past 25 the two stores keep other
/// ones, because they order IDs differently.
fn settle(doc: &mut Value) {
    if let Some(list) = doc.get_mut("releases").and_then(Value::as_array_mut) {
        list.sort_by_key(|r| r["id"].as_str().unwrap_or_default().to_owned());
        if list.len() >= 25 {
            list.fill(Value::Null);
        }
    }
}

pub(super) async fn run(pool: &PgPool, records: usize) -> Result<()> {
    let db = ClickHouse::connect()?;
    let state = Manifest::load(&db).await?;
    let mirror = Archived::from_manifest(ClickHouse::connect()?, &state)?;
    let list = super::columnar::ids(state.batches.iter().map(|b| b.id));
    let reader = pg::Mirror::unchecked(pool.clone());
    let held: Vec<(i16, i64, i32, i32)> = sqlx::query_as(
        "SELECT kind,count(*),min(id),max(id) FROM mb.item WHERE sequence IS NOT NULL GROUP BY kind",
    )
    .fetch_all(pool)
    .await?;
    let mut kinds = Vec::new();
    for &kind in TYPES {
        let number = pg::kind_id(kind)?;
        let source: u64 = db
            .query(
                &format!(
                    "SELECT count() FROM (SELECT mbid FROM heya_mb_item
                     WHERE kind='{kind}' AND batch IN ({list}) GROUP BY mbid)
                     SETTINGS optimize_aggregation_in_order=1,max_threads=2,max_memory_usage=3000000000 FORMAT TSV"
                ),
                &[],
                vec![],
            )
            .await?
            .trim()
            .parse()
            .context("record count")?;
        let Some(&(_, count, low, high)) = held.iter().find(|h| h.0 == number) else {
            kinds.push(json!({"kind": kind, "clickhouse": source, "postgres": 0}));
            continue;
        };
        // Records of a kind were numbered together.
        let sample: Vec<Uuid> = sqlx::query_scalar(
            "SELECT mbid FROM mb.item WHERE id IN (
                 SELECT ($1::int8+floor(random()*($2::int8-$1::int8+1)))::int4
                 FROM generate_series(1,$3::int8*2))
             AND kind=$4 AND sequence IS NOT NULL ORDER BY random() LIMIT $3",
        )
        .bind(i64::from(low))
        .bind(i64::from(high))
        .bind(i64::try_from(records)?)
        .bind(number)
        .fetch_all(pool)
        .await?;
        let mut report = Report::new();
        let mut spent = [Duration::ZERO; 2];
        for &id in &sample {
            let started = Instant::now();
            let a = mirror.get(kind, id).await?;
            spent[0] += started.elapsed();
            let started = Instant::now();
            let b = reader.get(kind, id).await?;
            spent[1] += started.elapsed();
            match (a, b) {
                (Some(mut a), Some(mut b)) => {
                    settle(&mut a);
                    settle(&mut b);
                    differ("", &a, &b, id, &mut report);
                }
                (a, _) => {
                    let side = if a.is_some() {
                        "PostgreSQL"
                    } else {
                        "ClickHouse"
                    };
                    note(
                        format!("record absent from {side}"),
                        Value::Null,
                        id,
                        &mut report,
                    );
                }
            }
        }
        let average = |spent: Duration| spent.as_secs_f64() * 1000.0 / sample.len().max(1) as f64;
        eprintln!(
            "{kind} · {} compared · {} kinds of difference",
            sample.len(),
            report.len()
        );
        kinds.push(json!({
            "kind": kind, "clickhouse": source, "postgres": count, "compared": sample.len(),
            "clickhouse_ms": average(spent[0]), "postgres_ms": average(spent[1]),
            "differences": report.iter().map(|(path, (n, example))| json!([path, n, example])).collect::<Vec<_>>(),
        }));
    }
    // Rows of the newest version of each owner, against all published rows. An
    // owner whose newest version has none still counts with an older one.
    let mut rows = Vec::new();
    for (table, group, owner) in [
        ("heya_mb_track", "'release'", "release"),
        ("heya_mb_link", "source_kind", "source"),
    ] {
        let counts = db
            .query_long(
                &format!(
                    "SELECT kind,sum(total),sum(newest),uniqExactIf(owner,versions>1) FROM (
                         SELECT kind,owner,sum(n) AS total,argMax(n,(sequence,batch)) AS newest,count() AS versions
                         FROM (SELECT {group} AS kind,{owner} AS owner,batch,any(sequence) AS sequence,count() AS n
                               FROM {table} WHERE batch IN ({list}) GROUP BY kind,owner,batch)
                         GROUP BY kind,owner)
                     GROUP BY kind ORDER BY kind
                     SETTINGS max_threads=2,max_memory_usage=8000000000,
                         max_bytes_before_external_group_by=2000000000 FORMAT TSV"
                ),
                &[],
            )
            .await?;
        for line in counts.lines() {
            let v: Vec<&str> = line.split('\t').collect();
            rows.push(
                json!({"table": table, "kind": v.first(), "published": v.get(1),
                "newest": v.get(2), "owners_with_versions": v.get(3)}),
            );
        }
    }
    let loaded: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name,rows FROM mb.load_stage WHERE name LIKE 'links:%' OR name='tracks'",
    )
    .fetch_all(pool)
    .await?;
    crate::cli::json(&json!({ "kinds": kinds, "rows": rows, "loaded": loaded }))
}
