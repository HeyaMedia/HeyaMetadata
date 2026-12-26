//! Explicit, bounded development data. Only the normal worker talks to providers.
use super::{
    coverage,
    lookup::{self, Decision, Discovery},
};
use anyhow::{Context, Result, ensure};
use riverqueue::Client;
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    kind: String,
    scheme: String,
    ids: Vec<String>,
    #[serde(default)]
    sections: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SeedFile {
    Groups(Vec<Group>),
    Coverage(coverage::Plan),
}

#[allow(clippy::large_enum_variant)]
enum Task {
    Discover(Discovery, Vec<String>),
    Section(Uuid, String),
    Backfill(coverage::Prepared),
}

fn plan(groups: Vec<Group>, lang: &str) -> Result<VecDeque<Task>> {
    let mut tasks = VecDeque::new();
    for group in groups {
        ensure!(!group.ids.is_empty(), "expected provider IDs");
        for value in group.ids {
            let item = Discovery {
                kind: group.kind.clone(),
                ids: [(group.scheme.clone(), value.clone())].into(),
                language: Some(lang.into()),
                ..Default::default()
            };
            ensure!(
                lookup::primary(&item.kind, &item.ids, lang).is_some(),
                "invalid {} ID {} for {}",
                group.scheme,
                value,
                item.kind
            );
            tasks.push_back(Task::Discover(item, group.sections.clone()));
        }
    }
    ensure!(!tasks.is_empty(), "empty seed");
    Ok(tasks)
}

/// Ask once, or ask again about what was pending. Asking joins the same source.
async fn ask(pool: &PgPool, jobs: &Client, lang: &str, task: &Task) -> Result<Decision> {
    let actor = Uuid::nil();
    match task {
        Task::Discover(item, _) => lookup::discover(pool, jobs, actor, item).await,
        Task::Section(id, section) => {
            lookup::ensure_section(pool, jobs, actor, *id, lang, section, false).await
        }
        Task::Backfill(entry) => entry.admit(pool, jobs).await,
    }
}

pub async fn run(
    pool: &PgPool,
    jobs: &Client,
    lang: &str,
    file: &Path,
) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::<String, usize>::new();
    let mut tasks = match serde_json::from_slice(&std::fs::read(file)?)? {
        SeedFile::Groups(groups) => plan(groups, lang)?,
        SeedFile::Coverage(plan) => {
            let (entries, skipped) = plan.prepare(pool, lang).await?;
            if skipped > 0 {
                counts.insert("skipped".into(), skipped);
            }
            entries.into_iter().map(Task::Backfill).collect()
        }
    };
    let mut pending = VecDeque::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(900);
    // Leave room in the queue for interactive use.
    while !tasks.is_empty() || !pending.is_empty() {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "seed timed out, check the worker and run again"
        );
        while pending.len() < 48 {
            let Some(task) = tasks.pop_front() else { break };
            pending.push_back(task);
        }
        for _ in 0..pending.len() {
            let Some(task) = pending.pop_front() else {
                break;
            };
            let result = ask(pool, jobs, lang, &task).await?;
            let state = match result.state.as_str() {
                "pending" => {
                    pending.push_back(task);
                    continue;
                }
                "resolved" => {
                    if let Task::Discover(_, sections) = task {
                        let id = result.entity_id.context("missing item")?;
                        tasks.extend(sections.into_iter().map(|s| Task::Section(id, s)));
                    }
                    "ready"
                }
                "full" => anyhow::bail!("queue saturated, run again when capacity is available"),
                "invalid" => "inapplicable",
                "no_match" => "missing",
                state => state,
            };
            *counts.entry(state.to_owned()).or_default() += 1;
        }
        if !pending.is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_is_finite_and_uses_supported_primary_keys() {
        let groups = serde_json::from_slice(include_bytes!("../../seeds/showcase.json")).unwrap();
        let tasks = plan(groups, "en-US").unwrap();
        assert!(tasks.len() >= 100);
        let invalid =
            serde_json::from_str(r#"[{"kind":"tv","scheme":"tmdb","ids":["0"]}]"#).unwrap();
        assert!(plan(invalid, "en-US").is_err());
    }
}
