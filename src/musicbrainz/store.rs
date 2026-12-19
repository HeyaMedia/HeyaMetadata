use super::columnar::{self, Mirror};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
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
    // No transaction or persistent changes while waiting for the network.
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
    let use_ch = if old.is_none() {
        match std::env::var("HEYA_METADATA_MUSICBRAINZ_STORAGE").as_deref() {
            Ok("clickhouse") => true,
            Ok("postgres") => false,
            Err(_) => {
                sqlx::query_scalar("SELECT hybrid FROM service_identity")
                    .fetch_one(&mut *conn)
                    .await?
            }
            _ => anyhow::bail!("choose postgres or clickhouse for the mirror"),
        }
    } else {
        columnar::enabled(conn).await?
    };
    let upload = if use_ch {
        if let Some(state) = old {
            columnar::verify_manifest(conn).await?;
            if inventory == Some(&state.kinds) && n == state.snapshot {
                eprintln!("Snapshot {n} already published");
                return Ok(());
            }
        }
        Some(columnar::upload(conn, n).await?)
    } else {
        None
    };
    let mut tx = conn.begin().await?;
    if old.is_none() {
        ensure!(inventory.is_some(), "snapshot required");
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut *tx)
            .await?;
    }
    let (written, removed) = if let Some((batch, records)) = upload {
        if old.is_none() {
            sqlx::query("CREATE TABLE mb_index.clickhouse_batch(batch uuid PRIMARY KEY,sequence bigint NOT NULL,records bigint NOT NULL,retired_at timestamptz)")
                .execute(&mut *tx).await?;
        }
        if inventory.is_some() {
            sqlx::query("UPDATE mb_index.clickhouse_batch SET retired_at=now() WHERE sequence<=$1 AND retired_at IS NULL")
                .bind(n)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO mb_index.clickhouse_batch(batch,sequence,records) VALUES ($1,$2,$3)",
        )
        .bind(batch)
        .bind(n)
        .bind(records)
        .execute(&mut *tx)
        .await?;
        (records as u64, 0)
    } else {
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
        "Committed {n} · {written} written · {removed} removed · {} missing",
        missing.len()
    );
    Ok(())
}

pub(super) async fn status(conn: &mut PgConnection) -> Result<()> {
    let state = checkpoint(conn).await?;
    if state.is_none() {
        return crate::cli::json(&json!({"checkpoint":null}));
    }
    let mut info: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
        'checkpoint', (SELECT to_jsonb(c)-'singleton' FROM mb_index.checkpoint c),
        'storage_bytes',pg_total_relation_size('mb_index.document'),
        'gaps',(SELECT count(*) FROM mb_index.gap),
        'first_gaps',coalesce((SELECT jsonb_agg(g) FROM
          (SELECT sequence,kind FROM mb_index.gap ORDER BY sequence,kind LIMIT 20) g),'[]'),
        'types',(SELECT jsonb_agg(s) FROM (
             SELECT kind,count(*) AS records,sum(raw_bytes) AS raw_bytes FROM mb_index.document
             GROUP BY kind ORDER BY kind) s))",
    )
    .fetch_one(&mut *conn)
    .await?;
    if columnar::enabled(conn).await? {
        let extra = Mirror::open(conn).await?.stats().await?;
        info.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
    } else {
        info["storage"] = json!("postgres");
    }
    crate::cli::json(&info)
}

pub(super) async fn get(conn: &mut PgConnection, kind: &str, id: Uuid) -> Result<()> {
    required(conn).await?;
    if columnar::enabled(conn).await? {
        let body = Mirror::open(conn)
            .await?
            .get(kind, id)
            .await?
            .context("document not found in mirror")?;
        return crate::cli::json(&body);
    }
    let body: Value =
        sqlx::query_scalar("SELECT body FROM mb_index.document WHERE kind=$1 AND mbid=$2")
            .bind(kind)
            .bind(id)
            .fetch_optional(conn)
            .await?
            .context("document not found in mirror")?;
    crate::cli::json(&body)
}

pub(super) async fn list(conn: &mut PgConnection, id: Uuid, groups: bool) -> Result<()> {
    let state = required(conn).await?;
    let kind = if groups { "release-group" } else { "release" };
    ensure!(state.kinds.iter().any(|k| k == kind), "import {kind} first");
    if columnar::enabled(conn).await? {
        return crate::cli::json(&Mirror::open(conn).await?.list(id, groups).await?);
    }
    let rows: Vec<Value> = if groups {
        sqlx::query_scalar("SELECT jsonb_build_object('id',mbid,'title',body->'title','date',body->'first-release-date')
             FROM mb_index.document WHERE kind='release-group' AND
                 (body->'artist-credit') @> $1 ORDER BY nullif(body->>'first-release-date','') DESC NULLS LAST,mbid")
            .bind(json!([{"artist":{"id":id}}])).fetch_all(conn).await?
    } else {
        sqlx::query_scalar(
            "SELECT jsonb_build_object('id',mbid,'title',body->'title','date',body->'date')
             FROM mb_index.document WHERE kind='release' AND body#>>'{release-group,id}'=$1
             ORDER BY nullif(body->>'date','') DESC NULLS LAST,mbid",
        )
        .bind(id.to_string())
        .fetch_all(conn)
        .await?
    };
    crate::cli::json(&rows)
}
