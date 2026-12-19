//! Explicit, bounded development data. Only the normal worker talks to providers.
use super::{
    coverage,
    lookup::{self, Discovery},
};
use anyhow::{Context, Result, ensure};
use riverqueue::Client;
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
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

enum Task {
    Discover(Discovery, Vec<String>),
    Section(Uuid, String),
    Backfill(coverage::Prepared),
}

fn plan(groups: Vec<Group>, lang: &str) -> Result<VecDeque<Task>> {
    let mut tasks = VecDeque::new();
    let mut budget = 0;
    for group in groups {
        ensure!(!group.ids.is_empty(), "expected provider IDs");
        budget += group.ids.len() * (1 + group.sections.len());
        ensure!(budget <= 1000, "seed exceeds 1000 lookups");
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

fn enrich(tasks: &mut VecDeque<Task>, id: Uuid, sections: Vec<String>) {
    tasks.extend(sections.into_iter().map(|name| Task::Section(id, name)));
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
    let mut pending = HashMap::<Uuid, Vec<String>>::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(900);
    let actor = Uuid::nil();
    // Leave room under the CLI's 100 outstanding requests for interactive use.
    while !tasks.is_empty() || !pending.is_empty() {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "seed timed out, check the worker and run again"
        );
        while pending.len() < 48 {
            let Some(task) = tasks.pop_front() else { break };
            let (result, sections) = match task {
                Task::Discover(item, sections) => {
                    (lookup::discover(pool, jobs, actor, &item).await?, sections)
                }
                Task::Section(id, section) => (
                    lookup::ensure_section(pool, jobs, actor, id, lang, &section, false).await?,
                    Vec::new(),
                ),
                Task::Backfill(entry) => (entry.admit(pool, jobs).await?, Vec::new()),
            };
            match result.state.as_str() {
                "pending" => {
                    let generation = result.request_id.context("missing generation")?;
                    pending.entry(generation).or_default().extend(sections);
                }
                "resolved" => {
                    enrich(
                        &mut tasks,
                        result.entity_id.context("missing entity")?,
                        sections,
                    );
                    *counts.entry("ready".into()).or_default() += 1;
                }
                "full" => anyhow::bail!("queue saturated, run again when capacity is available"),
                "invalid" => *counts.entry("inapplicable".into()).or_default() += 1,
                "no_match" => *counts.entry("missing".into()).or_default() += 1,
                state => *counts.entry(state.into()).or_default() += 1,
            }
        }
        if pending.is_empty() {
            break;
        }
        // Poll only this invocation's generations. A superseded or failed lookup
        // is terminal. Do not retry sources or follow any returned links.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let done = sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
            "SELECT generation, coalesce(state, 'superseded'), entity_id
             FROM unnest($1::uuid[]) AS active(generation)
             LEFT JOIN source_record USING (generation)
             WHERE state IS NULL OR state NOT IN ('queued','running')",
        )
        .bind(pending.keys().copied().collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
        for (generation, state, id) in done {
            let sections = pending.remove(&generation).context("unknown generation")?;
            if state == "ready" {
                enrich(&mut tasks, id.context("missing entity")?, sections);
            }
            *counts.entry(state).or_default() += 1;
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
