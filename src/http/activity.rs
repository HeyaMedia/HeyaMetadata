//! Provider work only. Never return River arguments, IDs of clients,
//! search text, fingerprints, external identifiers or raw error messages.
use super::{ApiError, browse};
use crate::archive::{self, ClickHouse};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json as DbJson};
use uuid::Uuid;

#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Activity {
    jobs: Vec<Job>,
    throughput: Throughput,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Job {
    provider: String,
    kind: String,
    state: String,
    /// Available only to the operator, at the server itself.
    entity_id: Option<Uuid>,
    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    language: Option<String>,
    title: Option<String>,
    at: String,
    duration_ms: Option<i64>,
    error: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Throughput {
    completed_5m: i64,
    failed_5m: i64,
    completed_1h: i64,
}

pub(super) async fn recent(State(pool): State<PgPool>) -> Result<Json<Activity>, ApiError> {
    let details = browse::operator();
    let DbJson(mut result): DbJson<Activity> = sqlx::query_scalar(include_str!("activity.sql"))
        .bind(details)
        .fetch_one(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    if details && archive::catalog_enabled() {
        published_titles(&mut result.jobs)
            .await
            .map_err(ApiError::unavailable)?;
    }
    Ok(Json(result))
}

// Activity is public. Read titles only for the operator. Never include request
// data or provider payloads.
async fn published_titles(jobs: &mut [Job]) -> anyhow::Result<()> {
    let keys = jobs
        .iter()
        .filter_map(|job| job.entity_id.map(|id| format!("'{id}'")))
        .collect::<Vec<_>>()
        .join(",");
    if keys.is_empty() {
        return Ok(());
    }
    if crate::catalog::served::ON {
        let ids: Vec<Uuid> = jobs.iter().filter_map(|job| job.entity_id).collect();
        let rows = sqlx::query_as(
            "SELECT entity_id,language,title FROM projection WHERE entity_id=ANY($1) AND visible",
        )
        .bind(ids)
        .fetch_all(crate::catalog::served::pool()?)
        .await?;
        name(jobs, rows);
        return Ok(());
    }
    let data = ClickHouse::connect()?
        .query(
            &format!(
                "SELECT entity_id,language,title FROM heya_catalog
            WHERE deleted=0 AND entity_id IN ({keys}) FORMAT JSONCompactEachRow"
            ),
            &[],
            vec![],
        )
        .await?;
    let rows = data
        .lines()
        .map(serde_json::from_str::<(Uuid, String, String)>)
        .collect::<Result<Vec<_>, _>>()?;
    name(jobs, rows);
    Ok(())
}

/// Give each job the title of its record, in its own language when there is one.
fn name(jobs: &mut [Job], rows: Vec<(Uuid, String, String)>) {
    for job in jobs {
        job.title = rows
            .iter()
            .filter(|(id, _, _)| Some(*id) == job.entity_id)
            .min_by_key(|(_, lang, _)| {
                (
                    Some(lang) != job.language.as_ref(),
                    lang != "und",
                    lang != "en-US",
                    lang,
                )
            })
            .map(|(_, _, title)| title.clone());
    }
}
