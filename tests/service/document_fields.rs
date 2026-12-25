//! A full record of each kind keeps every field it has had. A field that a
//! change drops fails here until it is taken off the list by hand, or marked
//! with `-` and one word that says why.

use std::collections::BTreeSet;

use serde_json::Value;

use super::support::{Postgres, Service};

const KINDS: &[(&str, u32)] = &[
    ("artist", 1001),
    ("album", 1003),
    ("release", 1004),
    ("song", 1005),
    ("film", 1010),
    ("show", 1020),
    ("season", 1021),
    ("episode", 1022),
    ("anime", 1030),
    ("anime_episode", 1032),
    ("person", 1040),
];

/// The names of the fields that hold something, those of a link by its relation.
fn names(value: &Value, path: &str, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let below = format!("{path}.{key}");
                // These are keyed by providers, countries or kinds of link.
                if matches!(
                    key.as_str(),
                    "ids" | "external_ids" | "counts" | "titles" | "certifications"
                ) {
                    for key in value.as_object().into_iter().flat_map(|m| m.keys()) {
                        found.insert(format!("{below}.{key}"));
                    }
                } else {
                    names(value, &below, found);
                }
            }
        }
        Value::Array(rows) => {
            for row in rows {
                match row["relation"].as_str() {
                    Some(relation) => names(row, &format!("{path}[{relation}]"), found),
                    None => names(row, &format!("{path}[]"), found),
                }
            }
        }
        Value::Null => {}
        _ => {
            found.insert(path.into());
        }
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_full_record_of_each_kind_keeps_its_fields() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "fields"]).await;
    db.sql(include_str!("document_fields.sql")).await;
    let running = service.start("serve").await;
    let mut found = BTreeSet::new();
    for (kind, id) in KINDS {
        let path = format!("/v1/catalog/00000000-0000-4000-8000-00000000{id}");
        let page = running.api().authenticated(&token, &path, 200).await;
        names(&page["record"], kind, &mut found);
        let path = format!("{path}/links");
        let page = running.api().authenticated(&token, &path, 200).await;
        names(&page["links"], &format!("{kind} links"), &mut found);
    }
    let list = include_str!("document_fields.txt");
    let kept: Vec<&str> = list
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with(['-', '#']))
        .collect();
    let lost: Vec<&&str> = kept.iter().filter(|name| !found.contains(**name)).collect();
    let all = found.iter().cloned().collect::<Vec<_>>().join("\n");
    assert!(lost.is_empty(), "lost: {lost:#?}\n\nfound:\n{all}");
    let new: Vec<&String> = found
        .iter()
        .filter(|n| !kept.contains(&n.as_str()))
        .collect();
    assert!(new.is_empty(), "not on the list: {new:#?}\n\nfound:\n{all}");
}
