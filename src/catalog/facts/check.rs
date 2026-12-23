//! Fill the fact tables from the saved documents, or prove on a sample that
//! they give every document back.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::{Connection, PgPool};
use uuid::Uuid;

use super::{load_sources, save, save_all};
use crate::catalog::model::Facts;

/// One saved document and where it came from.
struct Document {
    source: i32,
    entity: Uuid,
    provider: String,
    kind: String,
    external: String,
    language: String,
    facts: Result<Facts>,
}

impl Document {
    fn name(&self) -> String {
        format!(
            "{} {}/{}/{}/{}",
            self.source, self.provider, self.kind, self.external, self.language
        )
    }
}

/// The documents that `project` reads: those of a record, and imports.
const SOURCES: &str = "
    SELECT source_key,entity_id,provider,kind,external,language FROM source_record
    WHERE document IS NOT NULL AND entity_id IS NOT NULL AND provider<>'musicbrainz'
    UNION ALL
    SELECT i.source_key,i.entity_id,i.provider,e.kind,i.external,'und'
    FROM imported_source i JOIN entity e ON e.id=i.entity_id WHERE i.provider<>'musicbrainz'";

/// Read the documents as `project` does, from the archive where they moved.
async fn documents(pool: &PgPool, keys: &[i32]) -> Result<Vec<Document>> {
    #[derive(sqlx::FromRow)]
    struct Saved {
        source_key: i32,
        entity_id: Uuid,
        provider: String,
        kind: String,
        external: String,
        language: String,
        local: Option<String>,
        archive_id: Option<Uuid>,
        archive_sha: Option<Vec<u8>>,
    }
    let saved: Vec<Saved> = sqlx::query_as(
        "SELECT source_key,entity_id,provider,kind,external,language,
            CASE WHEN archive_id IS NULL THEN coalesce(facts,document)::text END AS local,
            archive_id,archive_sha
         FROM source_record WHERE source_key = ANY($1)
         UNION ALL
         SELECT i.source_key,i.entity_id,i.provider,e.kind,i.external,'und',
            CASE WHEN archive_id IS NULL THEN facts::text END,archive_id,archive_sha
         FROM imported_source i JOIN entity e ON e.id=i.entity_id WHERE i.source_key = ANY($1)
         ORDER BY 1",
    )
    .bind(keys)
    .fetch_all(pool)
    .await?;
    let refs: Vec<_> = saved
        .iter()
        .filter_map(|s| s.archive_id.zip(s.archive_sha.clone()))
        .collect();
    let archived = archived(&refs).await?;
    saved
        .into_iter()
        .map(|s| {
            let value = match s.archive_id {
                Some(id) => archived
                    .get(&id)
                    .cloned()
                    .context("missing archive document"),
                None => s
                    .local
                    .context("missing local document")
                    .and_then(|text| Ok(serde_json::from_str(&text)?)),
            };
            Ok(Document {
                source: s.source_key,
                entity: s.entity_id,
                provider: s.provider,
                kind: s.kind,
                external: s.external,
                language: s.language,
                facts: value.and_then(|v| Ok(serde_json::from_value(v)?)),
            })
        })
        .collect()
}

/// One request has a short time limit and fails as a whole, so ask for a few
/// at a time, and one by one after a failure. A document that is still missing
/// is reported with its source.
pub(super) async fn archived(refs: &[(Uuid, Vec<u8>)]) -> Result<BTreeMap<Uuid, Value>> {
    use crate::archive::evidence::documents;
    let mut found = BTreeMap::new();
    for chunk in refs.chunks(64) {
        match documents::<Value>(chunk).await {
            Ok(documents) => found.extend(documents),
            Err(first) => {
                let mut any = false;
                for one in chunk {
                    if let Ok(document) = documents::<Value>(std::slice::from_ref(one)).await {
                        any = true;
                        found.extend(document);
                    }
                }
                // Nothing at all means that the archive cannot be reached.
                if !any {
                    return Err(first);
                }
            }
        }
    }
    Ok(found)
}

/// Name the fields that differ. List positions are left out of the names.
fn differences(path: &str, a: &Value, b: &Value, found: &mut BTreeSet<String>) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (a.get(key), b.get(key)) {
                    (Some(a), Some(b)) => differences(&path, a, b, found),
                    (Some(_), None) => {
                        found.insert(format!("{path} (lost)"));
                    }
                    _ => {
                        found.insert(format!("{path} (added)"));
                    }
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                found.insert(format!("{path}[] (count)"));
            }
            for (a, b) in a.iter().zip(b) {
                differences(&format!("{path}[]"), a, b, found);
            }
        }
        _ => {
            if a != b {
                found.insert(path.to_owned());
            }
        }
    }
}

#[derive(Default)]
struct Report {
    checked: BTreeMap<(String, String), u64>,
    unequal: BTreeMap<(String, String), u64>,
    /// Documents by provider, kind and field, with one source as an example.
    fields: BTreeMap<(String, String, String), (u64, String)>,
}

impl Report {
    fn add(&mut self, document: &Document, problems: BTreeSet<String>) {
        let group = (document.provider.clone(), document.kind.clone());
        *self.checked.entry(group.clone()).or_default() += 1;
        if problems.is_empty() {
            return;
        }
        *self.unequal.entry(group.clone()).or_default() += 1;
        for field in problems {
            self.fields
                .entry((group.0.clone(), group.1.clone(), field))
                .or_insert_with(|| (0, document.name()))
                .0 += 1;
        }
    }

    fn print(&self) {
        println!("provider · kind · checked · different");
        for (group, checked) in &self.checked {
            let unequal = self.unequal.get(group).copied().unwrap_or_default();
            println!("{} · {} · {checked} · {unequal}", group.0, group.1);
        }
        if !self.fields.is_empty() {
            println!("\nprovider · kind · field · documents · example source");
        }
        for ((provider, kind, field), (count, example)) in &self.fields {
            println!("{provider} · {kind} · {field} · {count} · {example}");
        }
        println!(
            "\n{} checked, {} different",
            self.checked.values().sum::<u64>(),
            self.unequal.values().sum::<u64>()
        );
    }
}

/// Save and load a sample, spread over every provider and kind. Every
/// transaction is rolled back.
pub(crate) async fn check(pool: &PgPool, limit: i64) -> Result<()> {
    let keys: Vec<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT source_key FROM (
            SELECT source_key,row_number() OVER (PARTITION BY provider,kind ORDER BY source_key) AS n
            FROM ({SOURCES}) s) sample
         ORDER BY n,source_key LIMIT $1"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut report = Report::default();
    for page in keys.chunks(32) {
        let documents = documents(pool, page).await?;
        let mut tx = pool.begin().await?;
        // Write again what an earlier fill saved.
        sqlx::query("DELETE FROM fact WHERE source = ANY($1)")
            .bind(page)
            .execute(&mut *tx)
            .await?;
        let failed = save_each(&mut tx, &documents).await?;
        let entities: Vec<Uuid> = documents
            .iter()
            .map(|d| d.entity)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let loaded: BTreeMap<i32, Facts> = load_sources(&mut tx, &entities)
            .await?
            .into_iter()
            .map(|(_, key, _, input)| (key, input.facts))
            .collect();
        tx.rollback().await?;
        for document in &documents {
            let mut problems = BTreeSet::new();
            if let Some(error) = failed.get(&document.source) {
                problems.insert(error.clone());
            } else if let Ok(facts) = &document.facts {
                match loaded.get(&document.source) {
                    Some(read) if read == facts => {}
                    Some(read) => {
                        differences(
                            "",
                            &serde_json::to_value(facts)?,
                            &serde_json::to_value(read)?,
                            &mut problems,
                        );
                        if problems.is_empty() {
                            problems.insert("unequal, but equal as JSON".into());
                        }
                    }
                    None => {
                        problems.insert("not loaded".into());
                    }
                }
            }
            report.add(document, problems);
        }
    }
    report.print();
    Ok(())
}

/// Save the documents of a page in an open transaction, at once if they all
/// can be, and otherwise one by one to name those that cannot.
async fn save_each(
    tx: &mut crate::catalog::Tx<'_>,
    documents: &[Document],
) -> Result<BTreeMap<i32, String>> {
    let mut failed = BTreeMap::new();
    let mut sources = Vec::new();
    for document in documents {
        match &document.facts {
            Ok(facts) => sources.push((document.source, facts)),
            Err(error) => {
                failed.insert(document.source, format!("error: unreadable: {error:#}"));
            }
        }
    }
    let mut attempt = tx.begin().await?;
    if save_all(&mut attempt, &sources).await.is_ok() {
        attempt.commit().await?;
        return Ok(failed);
    }
    attempt.rollback().await?;
    for (source, facts) in sources {
        let mut attempt = tx.begin().await?;
        match save(&mut attempt, source, facts).await {
            Ok(_) => attempt.commit().await?,
            Err(error) => {
                attempt.rollback().await?;
                failed.insert(source, format!("error: {error:#}"));
            }
        }
    }
    Ok(failed)
}

/// Save one page. When the page fails, save its documents one by one, so that
/// one bad document is reported and the others are kept.
async fn save_page(pool: &PgPool, documents: &[Document]) -> Result<(usize, usize)> {
    let mut sources = Vec::new();
    let mut failed = 0;
    for document in documents {
        match &document.facts {
            Ok(facts) => sources.push((document.source, facts)),
            Err(error) => {
                failed += 1;
                eprintln!("failed {}: {error:#}", document.name());
            }
        }
    }
    let mut tx = pool.begin().await?;
    match save_all(&mut tx, &sources).await {
        Ok(written) => {
            tx.commit().await?;
            return Ok((written, failed));
        }
        Err(error) => {
            tx.rollback().await?;
            eprintln!("page failed, saving one by one: {error:#}");
        }
    }
    let mut written = 0;
    for (source, facts) in sources {
        let mut tx = pool.begin().await?;
        match save(&mut tx, source, facts).await {
            Ok(changed) => {
                tx.commit().await?;
                written += usize::from(changed);
            }
            Err(error) => {
                tx.rollback().await?;
                failed += 1;
                let name = documents.iter().find(|d| d.source == source);
                eprintln!(
                    "failed {}: {error:#}",
                    name.map(Document::name).unwrap_or_default()
                );
            }
        }
    }
    Ok((written, failed))
}

pub(crate) struct Fill {
    pub page: i64,
    pub after: i32,
    pub refresh: bool,
    pub skip: Vec<String>,
}

/// Fill the tables from every saved document, in order of source key. Without
/// `refresh`, sources that already have facts are passed over.
pub(crate) async fn fill(pool: &PgPool, options: Fill) -> Result<()> {
    let filter = "s.source_key > $1 AND NOT (s.provider = ANY($2))
        AND ($3 OR NOT EXISTS (SELECT FROM fact f WHERE f.source=s.source_key))";
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM ({SOURCES}) s WHERE {filter}"
    )))
    .bind(options.after)
    .bind(&options.skip)
    .bind(options.refresh)
    .fetch_one(pool)
    .await?;
    println!("{total} documents to read");
    let next = format!(
        "SELECT s.source_key FROM ({SOURCES}) s WHERE {filter} ORDER BY s.source_key LIMIT $4"
    );
    let started = Instant::now();
    let mut after = options.after;
    let (mut read, mut written, mut failed) = (0, 0, 0);
    loop {
        let keys: Vec<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(next.clone()))
            .bind(after)
            .bind(&options.skip)
            .bind(options.refresh)
            .bind(options.page)
            .fetch_all(pool)
            .await?;
        let Some(&last) = keys.last() else {
            break;
        };
        let documents = documents(pool, &keys).await?;
        let (saved, errors) = save_page(pool, &documents).await?;
        after = last;
        read += documents.len();
        written += saved;
        failed += errors;
        let rate = read as f64 / started.elapsed().as_secs_f64().max(0.001);
        println!(
            "{read}/{total} read · {written} written · {failed} failed · {rate:.0}/s · after {after}"
        );
    }
    println!("done: {read} read, {written} written, {failed} failed");
    Ok(())
}
