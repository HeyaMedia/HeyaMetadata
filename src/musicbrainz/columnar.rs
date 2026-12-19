//! Experimental MusicBrainz backing store. Upload immutable batches, then
//! publish their UUIDs and the feed checkpoint in one PostgreSQL commit.
//! Failed and superseded uploads are invisible even before physical cleanup.
use crate::archive::ClickHouse;
use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

pub(super) async fn enabled(conn: &mut PgConnection) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('mb_index.clickhouse_batch') IS NOT NULL")
            .fetch_one(conn)
            .await?,
    )
}

pub(super) async fn upload(conn: &mut PgConnection, n: i64) -> Result<(Uuid, i64)> {
    let db = ClickHouse::connect()?;
    let batch = Uuid::new_v4();
    let mut rows = sqlx::query_scalar::<_, String>(
        "SELECT json_build_object(
        'batch',$1::uuid,'kind',kind,'mbid',mbid,'sequence',$2::bigint,'raw_bytes',raw_bytes,
        'summary',CASE WHEN kind IN ('release-group','release') THEN jsonb_strip_nulls(jsonb_build_object(
            'id',mbid,'title',body->'title','artist-credit',body->'artist-credit','primary-type',body->'primary-type',
            'secondary-types',body->'secondary-types','first-release-date',body->'first-release-date',
            'country',body->'country','date',coalesce(body->'date',body->'first-release-date')))::text ELSE '' END,
        'date',coalesce(body->>'first-release-date',body->>'date',''),
        'album_group',CASE WHEN kind='release' THEN body#>>'{release-group,id}' END,
        'credits',CASE WHEN kind='release-group' THEN ARRAY(
            SELECT c#>>'{artist,id}' FROM jsonb_array_elements(body->'artist-credit') c
            WHERE c#>>'{artist,id}' IS NOT NULL) ELSE ARRAY[]::text[] END,
        'body',body::text)::text FROM pg_temp.mb_stage",
    )
    .bind(batch)
    .bind(n)
    .fetch(&mut *conn);
    let mut count = 0i64;
    let mut data = Vec::new();
    const INSERT: &str = "INSERT INTO heya_musicbrainz FORMAT JSONEachRow";
    while let Some(row) = rows.try_next().await? {
        data.extend_from_slice(row.as_bytes());
        data.push(b'\n');
        count += 1;
        if data.len() >= 16 << 20 {
            db.execute(INSERT, std::mem::take(&mut data)).await?;
        }
    }
    if !data.is_empty() {
        db.execute(INSERT, data).await?;
    }
    let observed = db
        .query(
            "SELECT count() FROM heya_musicbrainz WHERE batch={batch:UUID}",
            &[("batch", &batch.to_string())],
            vec![],
        )
        .await?;
    ensure!(
        count > 0 && observed.trim() == count.to_string(),
        "incomplete ClickHouse batch"
    );
    Ok((batch, count))
}

pub(crate) struct Mirror {
    db: ClickHouse,
    // UUIDs come exclusively from the typed, committed PostgreSQL manifest.
    batches: String,
}

impl Mirror {
    pub async fn open(conn: &mut PgConnection) -> Result<Self> {
        let batches: Vec<Uuid> =
            sqlx::query_scalar("SELECT batch FROM mb_index.clickhouse_batch WHERE retired_at IS NULL ORDER BY sequence")
                .fetch_all(conn)
                .await?;
        ensure!(!batches.is_empty(), "no published ClickHouse batches");
        Ok(Self {
            db: ClickHouse::connect()?,
            batches: batches
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(","),
        })
    }

    pub async fn get(&self, kind: &str, id: Uuid) -> Result<Option<Value>> {
        let text = self
            .db
            .query(
                &format!(
                    "SELECT body FROM heya_musicbrainz
            WHERE kind={{kind:String}} AND mbid={{id:UUID}} AND batch IN ({})
            ORDER BY sequence DESC LIMIT 1 FORMAT RawBLOB",
                    self.batches
                ),
                &[("kind", kind), ("id", &id.to_string())],
                vec![],
            )
            .await?;
        if text.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&text)?;
        ensure!(value["id"] == id.to_string(), "mirror identity mismatch");
        Ok(Some(value))
    }

    // Filter the relationship *after* selecting its newest version. An old
    // credit must disappear as soon as its replacement is published.
    pub async fn list(&self, id: Uuid, groups: bool) -> Result<Vec<Value>> {
        let (kind, predicate, filter) = if groups {
            (
                "release-group",
                "has(argMax(credits,sequence),{id:UUID})",
                "has(credits,{id:UUID})",
            )
        } else {
            (
                "release",
                "argMax(tuple(album_group),sequence).1={id:UUID}",
                "album_group={id:UUID}",
            )
        };
        let text = self
            .db
            .query(
                &format!(
                    "SELECT argMax(summary,sequence) FROM heya_musicbrainz
            WHERE kind='{kind}' AND batch IN ({batches}) AND mbid IN
                (SELECT mbid FROM heya_musicbrainz WHERE kind='{kind}' AND batch IN ({batches}) AND {filter})
            GROUP BY mbid HAVING {predicate}
            ORDER BY nullIf(argMax(date,sequence),'') DESC NULLS LAST,mbid FORMAT TabSeparatedRaw",
                    batches=self.batches
                ),
                &[("id", &id.to_string())],
                vec![],
            )
            .await?;
        text.lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    pub async fn stats(&self) -> Result<Value> {
        let data = self
            .db
            .query(
                &format!(
                    "SELECT kind,count() AS records,sum(bytes) AS raw_bytes FROM (
            SELECT kind,mbid,argMax(raw_bytes,sequence) AS bytes FROM heya_musicbrainz
            WHERE batch IN ({}) GROUP BY kind,mbid) GROUP BY kind ORDER BY kind
            SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow",
                    self.batches
                ),
                &[],
                vec![],
            )
            .await?;
        let rows = data
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        let bytes=self.db.query("SELECT sum(bytes_on_disk) FROM system.parts WHERE active AND database=currentDatabase() AND table='heya_musicbrainz'",&[],vec![]).await?;
        ensure!(
            !rows.is_empty(),
            "published MusicBrainz batches unavailable"
        );
        Ok(
            serde_json::json!({"storage":"clickhouse","storage_bytes":bytes.trim().parse::<i64>().context("storage size")?,"types":rows}),
        )
    }
}

// Detect a wrong ClickHouse database or an incomplete restore before advancing
// the PostgreSQL checkpoint. Check immutable batch counts, not serialized JSON.
pub(super) async fn verify_manifest(conn: &mut PgConnection) -> Result<()> {
    let mirror = Mirror::open(conn).await?;
    let expected: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT batch,records FROM mb_index.clickhouse_batch WHERE retired_at IS NULL",
    )
    .fetch_all(conn)
    .await?;
    let actual=mirror.db.query(&format!("SELECT batch,count() FROM heya_musicbrainz WHERE batch IN ({}) GROUP BY batch FORMAT TabSeparated",mirror.batches),&[],vec![]).await?;
    let counts = actual
        .lines()
        .map(|line| {
            let (batch, n) = line.split_once('\t').context("invalid batch count")?;
            Ok((Uuid::parse_str(batch)?, n.parse::<i64>()?))
        })
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    ensure!(
        expected
            .iter()
            .all(|(batch, n)| counts.get(batch) == Some(n)),
        "incomplete ClickHouse mirror, verify database and restore both stores"
    );
    Ok(())
}

pub(super) async fn prune(conn: &mut PgConnection) -> Result<()> {
    ensure!(enabled(conn).await?, "no ClickHouse mirror");
    verify_manifest(conn).await?;
    let retired:Vec<Uuid>=sqlx::query_scalar("SELECT batch FROM mb_index.clickhouse_batch WHERE retired_at<now()-interval '24 hours' ORDER BY retired_at LIMIT 500")
        .fetch_all(&mut *conn).await?;
    if !retired.is_empty() {
        let ids = retired
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        ClickHouse::connect()?.execute(&format!("ALTER TABLE heya_musicbrainz DELETE WHERE batch IN ({ids}) SETTINGS mutations_sync=1"),vec![]).await?;
        sqlx::query(
            "DELETE FROM mb_index.clickhouse_batch WHERE retired_at IS NOT NULL AND batch=ANY($1)",
        )
        .bind(&retired)
        .execute(conn)
        .await?;
    }
    println!("Pruned {} superseded batches", retired.len());
    Ok(())
}

impl Mirror {
    pub(super) async fn artists(&self, ids: &[Uuid]) -> Result<Vec<Value>> {
        let keys = ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        let response = self
            .db
            .query(
                &format!(
                    "SELECT argMax(body,sequence) FROM heya_musicbrainz WHERE kind='artist'
            AND mbid IN ({keys}) AND batch IN ({}) GROUP BY mbid FORMAT TabSeparatedRaw",
                    self.batches
                ),
                &[],
                vec![],
            )
            .await?;
        response
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }
}
