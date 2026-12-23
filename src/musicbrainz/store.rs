use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

/// Where the mirror stands, or stood in ClickHouse.
#[derive(Deserialize)]
pub(super) struct Checkpoint {
    pub kinds: Vec<String>,
    pub snapshot: i64,
    pub sequence: i64,
}

/// One writer at a time, for as long as its connection lives.
pub(super) async fn lock(conn: &mut PgConnection) -> Result<()> {
    let owned: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(18293431,1)")
        .fetch_one(conn)
        .await?;
    ensure!(owned, "another MusicBrainz import is running");
    Ok(())
}

/// The historical gaps fields count absent files, including quiet hours.
/// Import failures stop the command before publication and never appear here.
pub(super) fn report_omissions<'a>(
    report: &mut Value,
    sequence: i64,
    omissions: impl Iterator<Item = (i64, &'a str)>,
) {
    let mut by_kind = std::collections::BTreeMap::new();
    let mut recent = 0;
    let mut total = 0;
    let mut first = Vec::new();
    for (n, kind) in omissions {
        total += 1;
        *by_kind.entry(kind).or_insert(0_u64) += 1;
        if n > sequence - super::RECHECK_PACKETS {
            recent += 1;
        }
        if first.len() < 20 {
            first.push(json!({"sequence": n, "kind": kind}));
        }
    }
    report["gaps"] = json!(total);
    report["first_gaps"] = Value::Array(first);
    report["omissions_by_kind"] = json!(by_kind);
    report["files_to_recheck"] = json!(recent);
}
