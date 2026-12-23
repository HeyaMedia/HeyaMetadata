//! Which fields the saved documents fill, to decide which columns the fact
//! tables need. It reads by primary keys, so it runs before migration 0011.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::check::archived;
use crate::catalog::model::Facts;

/// A saved document that is still to be decoded.
#[derive(sqlx::FromRow)]
struct Saved {
    provider: String,
    kind: String,
    local: Option<String>,
    archive_id: Option<Uuid>,
    archive_sha: Option<Vec<u8>>,
}

/// How often one field is filled.
#[derive(Default)]
struct Field {
    count: u64,
    providers: BTreeSet<String>,
    /// The value, while every one seen was the same scalar.
    value: Option<Value>,
    varies: bool,
}

impl Field {
    fn add(&mut self, provider: &str, values: &[&Value]) {
        self.count += 1;
        if !self.providers.contains(provider) {
            self.providers.insert(provider.to_owned());
        }
        for &value in values {
            if self.varies {
                break;
            }
            match &self.value {
                _ if value.is_array() || value.is_object() => self.varies = true,
                None => self.value = Some(value.clone()),
                Some(seen) if seen != value => self.varies = true,
                Some(_) => {}
            }
        }
    }

    /// The only value, shortened. Nothing when the values differ.
    fn constant(&self) -> String {
        match &self.value {
            Some(value) if !self.varies => value.to_string().chars().take(60).collect(),
            _ => String::new(),
        }
    }

    fn line(&self) -> String {
        let providers: Vec<&str> = self.providers.iter().map(String::as_str).collect();
        format!(
            "{} · {} · {}",
            self.count,
            providers.join(","),
            self.constant()
        )
    }
}

/// Collect the filled fields below `value`. A field is filled unless it is
/// null, an empty list or an empty map. The keys of a map are not fields.
fn walk<'a>(path: &str, value: &'a Value, found: &mut BTreeMap<String, Vec<&'a Value>>) {
    const MAPS: [&str; 7] = [
        "ids",
        "titles",
        "descriptions",
        "metrics",
        "album_covers",
        "external_ids",
        "certifications",
    ];
    let filled = match value {
        Value::Null => false,
        Value::Array(list) => !list.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    };
    if !filled {
        return;
    }
    if !path.is_empty() {
        found.entry(path.to_owned()).or_default().push(value);
    }
    let name = path.rsplit('.').next().unwrap_or_default();
    match value {
        Value::Array(list) => {
            let path = format!("{path}[]");
            for item in list {
                if item.is_object() || item.is_array() {
                    walk(&path, item, found);
                }
            }
        }
        // Watch services and regions are maps too.
        Value::Object(map)
            if MAPS.contains(&name)
                || matches!(path, "watch.providers" | "watch.regions")
                || path.ends_with(".offers") =>
        {
            let path = format!("{path}.*");
            for item in map.values() {
                walk(&path, item, found);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                walk(&path, item, found);
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct Usage {
    documents: BTreeMap<(String, String), u64>,
    unreadable: BTreeMap<(String, String), u64>,
    kinds: BTreeMap<String, u64>,
    relations: BTreeMap<String, Field>,
    links: BTreeMap<(String, String), Field>,
    facts: BTreeMap<(String, String), Field>,
}

impl Usage {
    fn add(&mut self, provider: &str, kind: &str, facts: &Facts) -> Result<()> {
        *self
            .documents
            .entry((provider.to_owned(), kind.to_owned()))
            .or_default() += 1;
        *self.kinds.entry(kind.to_owned()).or_default() += 1;
        let value = serde_json::to_value(facts)?;
        // Each field counts once for a document, however often a list holds it.
        let mut found = BTreeMap::new();
        if let Value::Object(map) = &value {
            for (key, item) in map {
                if key == "links" {
                    if item.as_array().is_some_and(|links| !links.is_empty()) {
                        found.insert(key.clone(), vec![item]);
                    }
                } else {
                    walk(key, item, &mut found);
                }
            }
        }
        for (path, values) in found {
            self.facts
                .entry((kind.to_owned(), path))
                .or_default()
                .add(provider, &values);
        }
        for link in value["links"].as_array().into_iter().flatten() {
            let relation = link["relation"].as_str().unwrap_or_default().to_owned();
            self.relations
                .entry(relation.clone())
                .or_default()
                .add(provider, &[]);
            let mut found = BTreeMap::new();
            walk("", link, &mut found);
            for (path, values) in found {
                self.links
                    .entry((relation.clone(), path))
                    .or_default()
                    .add(provider, &values);
            }
        }
        Ok(())
    }

    fn print(&self) {
        println!("# documents: provider · kind · read · unreadable");
        for (group, read) in &self.documents {
            let unreadable = self.unreadable.get(group).copied().unwrap_or_default();
            println!("{} · {} · {read} · {unreadable}", group.0, group.1);
        }
        for (group, unreadable) in &self.unreadable {
            if !self.documents.contains_key(group) {
                println!("{} · {} · 0 · {unreadable}", group.0, group.1);
            }
        }
        println!("\n# links: relation · field · links · providers · only value");
        for (relation, all) in &self.relations {
            println!("{relation} · (all) · {}", all.line());
            for ((of, field), usage) in &self.links {
                if of == relation {
                    println!("{relation} · {field} · {}", usage.line());
                }
            }
        }
        println!("\n# facts: kind · field · documents · providers · only value");
        for (kind, read) in &self.kinds {
            println!("{kind} · (all) · {read} ·  · ");
            for ((of, field), usage) in &self.facts {
                if of == kind {
                    println!("{kind} · {field} · {}", usage.line());
                }
            }
        }
    }

    /// Decode one page and count it.
    async fn read(&mut self, page: Vec<Saved>) -> Result<()> {
        let refs: Vec<_> = page
            .iter()
            .filter_map(|s| s.archive_id.zip(s.archive_sha.clone()))
            .collect();
        let documents = archived(&refs).await?;
        for saved in page {
            let value = match saved.archive_id {
                Some(id) => documents.get(&id).cloned(),
                None => saved
                    .local
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok()),
            };
            match value.and_then(|v| serde_json::from_value::<Facts>(v).ok()) {
                Some(facts) => self.add(&saved.provider, &saved.kind, &facts)?,
                None => {
                    *self
                        .unreadable
                        .entry((saved.provider, saved.kind))
                        .or_default() += 1;
                }
            }
        }
        Ok(())
    }
}

const PAGE: usize = 200;

/// Read up to `limit` documents of each provider and kind, chosen at random,
/// leaving MusicBrainz out. Nothing is written.
pub(crate) async fn link_usage(pool: &PgPool, limit: i64) -> Result<()> {
    let mut usage = Usage::default();

    let keys: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT provider,kind,external,language FROM (
            SELECT provider,kind,external,language,
                row_number() OVER (PARTITION BY provider,kind ORDER BY random()) AS n
            FROM source_record
            WHERE document IS NOT NULL AND entity_id IS NOT NULL AND provider<>'musicbrainz') s
         WHERE n <= $1 ORDER BY 1,2,3,4",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    eprintln!("{} fetched documents to read", keys.len());
    let mut read = 0;
    for page in keys.chunks(PAGE) {
        let saved: Vec<Saved> = sqlx::query_as(
            "SELECT s.provider,s.kind,
                CASE WHEN s.archive_id IS NULL THEN coalesce(s.facts,s.document)::text END AS local,
                s.archive_id,s.archive_sha
             FROM source_record s
             JOIN unnest($1::text[],$2::text[],$3::text[],$4::text[])
                AS k(provider,kind,external,language)
             USING (provider,kind,external,language)",
        )
        .bind(page.iter().map(|k| k.0.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.1.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.2.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.3.clone()).collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
        usage.read(saved).await?;
        read += page.len();
        eprintln!("{read}/{} fetched", keys.len());
    }

    let keys: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT entity_id,provider,external,kind FROM (
            SELECT i.entity_id,i.provider,i.external,e.kind,
                row_number() OVER (PARTITION BY i.provider,e.kind ORDER BY random()) AS n
            FROM imported_source i JOIN entity e ON e.id=i.entity_id
            WHERE i.provider<>'musicbrainz') s
         WHERE n <= $1 ORDER BY 1,2,3",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    eprintln!("{} imported documents to read", keys.len());
    let mut read = 0;
    for page in keys.chunks(PAGE) {
        let saved: Vec<Saved> = sqlx::query_as(
            "SELECT i.provider,k.kind,
                CASE WHEN i.archive_id IS NULL THEN i.facts::text END AS local,
                i.archive_id,i.archive_sha
             FROM imported_source i
             JOIN unnest($1::uuid[],$2::text[],$3::text[],$4::text[])
                AS k(entity_id,provider,external,kind)
             USING (entity_id,provider,external)",
        )
        .bind(page.iter().map(|k| k.0).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.1.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.2.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|k| k.3.clone()).collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
        usage.read(saved).await?;
        read += page.len();
        eprintln!("{read}/{} imported", keys.len());
    }

    usage.print();
    Ok(())
}
