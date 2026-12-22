use super::{columnar::Mirror, direct};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

#[derive(sqlx::FromRow, serde::Serialize, serde::Deserialize, Clone)]
pub(super) struct Checkpoint {
    pub kinds: Vec<String>,
    pub snapshot: i64,
    pub sequence: i64,
}

pub(super) async fn lock(conn: &mut PgConnection) -> Result<()> {
    let owned: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(18293431,1)")
        .fetch_one(&mut *conn)
        .await?;
    ensure!(owned, "another MusicBrainz import is running");
    if direct::enabled() {
        return Ok(());
    }
    // Only the standalone PostgreSQL backend uses a private table.
    sqlx::query(
        "CREATE TEMP TABLE mb_stage(
        kind text NOT NULL,
        raw_bytes int NOT NULL,
        body jsonb COMPRESSION lz4 NOT NULL,
        mbid uuid GENERATED ALWAYS AS ((body->>'id')::uuid) STORED,
        PRIMARY KEY(kind,mbid))",
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn checkpoint(conn: &mut PgConnection) -> Result<Option<Checkpoint>> {
    if direct::enabled() {
        return Ok(
            direct::Manifest::load(&crate::archive::ClickHouse::connect()?)
                .await?
                .checkpoint,
        );
    }
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('mb_index.checkpoint') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(None);
    }
    Ok(Some(
        sqlx::query_as("SELECT kinds,snapshot,sequence FROM mb_index.checkpoint WHERE singleton")
            .fetch_one(conn)
            .await?,
    ))
}

pub(super) async fn required(conn: &mut PgConnection) -> Result<Checkpoint> {
    checkpoint(conn)
        .await?
        .context("run musicbrainz snapshot first")
}

pub(super) async fn gaps(conn: &mut PgConnection, n: i64) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT kind FROM mb_index.gap WHERE sequence=$1 ORDER BY kind")
            .bind(n)
            .fetch_all(conn)
            .await?,
    )
}

pub(super) async fn publish(
    conn: &mut PgConnection,
    old: Option<&Checkpoint>,
    n: i64,
    inventory: Option<&[String]>,
    missing: &[String],
) -> Result<()> {
    let mut tx = conn.begin().await?;
    if old.is_none() {
        ensure!(inventory.is_some(), "snapshot required");
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut *tx)
            .await?;
    }
    let (written, removed) = {
        // A snapshot can lag an hourly import. Retain every observation newer
        // than the inventory, even if its JSON was unchanged in that hour.
        // Temporary tables receive no autovacuum statistics. Let the planner
        // distinguish a small hourly delta from a full inventory.
        sqlx::query("ANALYZE pg_temp.mb_stage")
            .execute(&mut *tx)
            .await?;
        let written = sqlx::query(
            "MERGE INTO mb_index.document d USING pg_temp.mb_stage s
         ON d.kind=s.kind AND d.mbid=s.mbid
         WHEN MATCHED AND d.sequence <= $1 AND (NOT $2 OR d.body IS DISTINCT FROM s.body)
           THEN UPDATE SET sequence=$1, raw_bytes=s.raw_bytes, body=s.body
         WHEN NOT MATCHED THEN INSERT (kind,mbid,sequence,raw_bytes,body)
             VALUES (s.kind,s.mbid,$1,s.raw_bytes,s.body)",
        )
        .bind(n)
        .bind(inventory.is_some())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let removed = if let Some(kinds) = inventory {
            sqlx::query(
            "DELETE FROM mb_index.document d WHERE d.sequence <= $1 AND d.kind=ANY($2)
              AND NOT EXISTS (SELECT FROM pg_temp.mb_stage s WHERE s.kind=d.kind AND s.mbid=d.mbid)")
            .bind(n).bind(kinds).execute(&mut *tx).await?.rows_affected()
        } else {
            0
        };
        (written, removed)
    };
    if let Some(kinds) = inventory {
        sqlx::query("DELETE FROM mb_index.gap WHERE sequence <= $1")
            .bind(n)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO mb_index.checkpoint AS c(kinds,snapshot,sequence)
            VALUES ($1,$2,$2) ON CONFLICT(singleton) DO UPDATE SET kinds=$1,snapshot=$2,
            sequence=greatest(c.sequence,$2),updated_at=now()",
        )
        .bind(kinds)
        .bind(n)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("DELETE FROM mb_index.gap WHERE sequence=$1")
            .bind(n)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO mb_index.gap(sequence,kind) SELECT $1,unnest($2::text[])")
            .bind(n)
            .bind(missing)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE mb_index.checkpoint SET sequence=greatest(sequence,$1),updated_at=now() WHERE singleton")
            .bind(n).execute(&mut *tx).await?;
    }
    sqlx::query("TRUNCATE pg_temp.mb_stage")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    eprintln!(
        "Committed {n} · {written} written · {removed} removed · {} types omitted",
        missing.len()
    );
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

pub(super) async fn status(conn: &mut PgConnection) -> Result<()> {
    if direct::enabled() {
        return direct::status().await;
    }
    let Some(state) = checkpoint(conn).await? else {
        return crate::cli::json(&json!({"checkpoint":null}));
    };
    let omissions: Vec<(i64, String)> =
        sqlx::query_as("SELECT sequence,kind FROM mb_index.gap ORDER BY sequence,kind")
            .fetch_all(&mut *conn)
            .await?;
    let mut info: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
        'checkpoint', (SELECT to_jsonb(c)-'singleton' FROM mb_index.checkpoint c),
        'storage_bytes',pg_total_relation_size('mb_index.document'),
        'types',(SELECT jsonb_agg(s) FROM (
             SELECT kind,count(*) AS records,sum(raw_bytes) AS raw_bytes FROM mb_index.document
             GROUP BY kind ORDER BY kind) s))",
    )
    .fetch_one(&mut *conn)
    .await?;
    report_omissions(
        &mut info,
        state.sequence,
        omissions.iter().map(|(n, kind)| (*n, kind.as_str())),
    );
    info["storage"] = json!("postgres");
    crate::cli::json(&info)
}

pub(super) async fn document<'a>(
    pg: impl sqlx::PgExecutor<'a>,
    mirror: Option<&Mirror>,
    kind: &str,
    id: Uuid,
) -> Result<Option<Value>> {
    if let Some(mirror) = mirror {
        return mirror.get(kind, id).await;
    }
    Ok(
        sqlx::query_scalar("SELECT body FROM mb_index.document WHERE kind=$1 AND mbid=$2")
            .bind(kind)
            .bind(id)
            .fetch_optional(pg)
            .await?,
    )
}

pub(super) async fn get(conn: &mut PgConnection, kind: &str, id: Uuid) -> Result<()> {
    required(conn).await?;
    let mirror = Mirror::if_enabled().await?;
    let body = document(conn, mirror.as_ref(), kind, id)
        .await?
        .context("document not found in mirror")?;
    crate::cli::json(&body)
}

#[derive(Clone, Copy)]
pub(crate) enum Relation {
    Groups,
    Releases,
}

impl Relation {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Groups => "release-group",
            Self::Releases => "release",
        }
    }

    // Only the CLI requests an unbounded list. A provider page needs the
    // total *before* pagination, from the same snapshot as its items.
    pub(super) async fn read<'a>(
        self,
        pg: impl sqlx::PgExecutor<'a>,
        mirror: Option<&Mirror>,
        id: Uuid,
        offset: Option<u64>,
    ) -> Result<Related> {
        let limit = offset.map(|_| crate::catalog::music::PAGE_SIZE as i64);
        let start = i64::try_from(offset.unwrap_or_default())?;
        let rows: Vec<(i64, Value)> = match (mirror, self) {
            (Some(db), _) => db.list(id, self, limit, start).await?,
            (None, Self::Groups) => sqlx::query_as(
                "SELECT count(*) OVER (), CASE WHEN $2::bigint IS NULL THEN
                    jsonb_build_object('id',mbid,'title',body->'title','date',body->'first-release-date')
                 ELSE jsonb_build_object('id',mbid,'title',body->'title','artist-credit',body->'artist-credit',
                    'primary-type',body->'primary-type','secondary-types',body->'secondary-types','aliases',body->'aliases',
                    'first-release-date',body->'first-release-date') END
                 FROM mb_index.document WHERE kind='release-group' AND (body->'artist-credit') @> $1
                 ORDER BY nullif(body->>'first-release-date','') DESC NULLS LAST,mbid
                 LIMIT $2 OFFSET $3",
            )
            .bind(json!([{"artist":{"id":id}}]))
            .bind(limit)
            .bind(start)
            .fetch_all(pg)
            .await?,
            (None, Self::Releases) => sqlx::query_as(
                "SELECT count(*) OVER (), CASE WHEN $2::bigint IS NULL THEN
                    jsonb_build_object('id',mbid,'title',body->'title','date',body->'date')
                 ELSE jsonb_build_object('id',mbid,'title',body->'title','date',body->'date','country',body->'country') END
                 FROM mb_index.document WHERE kind='release' AND body#>>'{release-group,id}'=$1
                 ORDER BY nullif(body->>'date','') DESC NULLS LAST,mbid
                 LIMIT $2 OFFSET $3",
            )
            .bind(id.to_string())
            .bind(limit)
            .bind(start)
            .fetch_all(pg)
            .await?,
        };
        Ok(Related {
            total: rows.first().map_or(0, |row| row.0),
            items: rows.into_iter().map(|(_, item)| item).collect(),
        })
    }
}

pub(super) struct Related {
    pub total: i64,
    pub items: Vec<Value>,
}

pub(super) async fn list(conn: &mut PgConnection, id: Uuid, relation: Relation) -> Result<()> {
    let state = required(conn).await?;
    let kind = relation.kind();
    ensure!(state.kinds.iter().any(|k| k == kind), "import {kind} first");
    let mirror = Mirror::if_enabled().await?;
    let list = relation.read(conn, mirror.as_ref(), id, None).await?;
    crate::cli::json(&list.items)
}
