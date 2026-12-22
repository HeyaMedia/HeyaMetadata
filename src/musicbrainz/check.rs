//! Compare rebuilt records with their source documents. The sample goes into
//! a batch that is never published and is removed afterwards.
use super::{archive, columnar::Mirror, stream::Seen};
use crate::archive::ClickHouse;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use uuid::Uuid;

type Report = BTreeMap<String, (u64, String)>;

/// Copies of another record. Its own row holds everything but the name.
fn reference(path: &str) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(
        last,
        "area" | "begin-area" | "end-area" | "artist" | "label" | "url"
    ) || path.rsplit_once(".relations[].").is_some_and(|(_, rest)| {
        !rest.contains('.') && !rest.starts_with("attribute") && !rest.contains('-')
            || rest == "release_group"
    })
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(b) => !b,
        _ => false,
    }
}

fn differ(path: &str, source: &Value, rebuilt: &Value, out: &mut Report) {
    let mut note = |what: &str| {
        let entry = out.entry(format!("{path} {what}")).or_insert_with(|| {
            let show = |v: &Value| v.to_string().chars().take(160).collect::<String>();
            (0, format!("{} / {}", show(source), show(rebuilt)))
        });
        entry.0 += 1;
    };
    match (source, rebuilt) {
        (Value::Object(a), Value::Object(b)) => {
            let copy = reference(path);
            for (key, value) in a {
                match b.get(key) {
                    Some(other) => differ(&format!("{path}.{key}"), value, other, out),
                    None if copy || empty(value) => {}
                    None => differ(&format!("{path}.{key}"), value, &Value::Null, out),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                note("length");
            }
            for (a, b) in a.iter().zip(b) {
                differ(&format!("{path}[]"), a, b, out);
            }
        }
        (Value::Number(a), Value::Number(b))
            if a.as_f64()
                .zip(b.as_f64())
                .is_some_and(|(a, b)| (a - b).abs() < 1e-4) => {}
        (a, b) if a == b => {}
        (a, b) if empty(a) && empty(b) => note("empty in another way"),
        _ => note("DIFFERENT"),
    }
}

pub(super) async fn run(path: &Path, kind: &str, records: usize) -> Result<()> {
    let db = ClickHouse::connect()?;
    super::direct::init(&db).await?;
    let (sequence, lines) = archive::sample(path, kind, records).await?;
    let batch = Uuid::new_v4();
    let seen = Arc::new(Seen::default());
    archive::write_lines(batch, sequence, kind, &lines, &seen).await?;
    let mirror = Mirror::single(db, batch);
    let mut report = Report::new();
    let mut missing = 0;
    let started = std::time::Instant::now();
    for group in lines.chunks(32) {
        let mut reads = tokio::task::JoinSet::new();
        for line in group {
            let source: Value = serde_json::from_slice(line)?;
            let id: Uuid = source["id"].as_str().context("record ID")?.parse()?;
            let (mirror, kind) = (
                Mirror::single(ClickHouse::connect()?, batch),
                kind.to_owned(),
            );
            reads.spawn(
                async move { Ok::<_, anyhow::Error>((source, mirror.get(&kind, id).await?)) },
            );
        }
        while let Some(read) = reads.join_next().await {
            let (source, rebuilt) = read??;
            match rebuilt {
                Some(rebuilt) => differ("", &source, &rebuilt, &mut report),
                None => missing += 1,
            }
        }
    }
    let average = started.elapsed().as_millis() as usize / lines.len().max(1);
    mirror.remove().await?;
    crate::cli::json(&json!({
        "kind": kind, "records": lines.len(), "missing": missing, "ms_each": average,
        "differences": report.iter().map(|(path, (n, example))| json!([path, n, example])).collect::<Vec<_>>(),
    }))
}
