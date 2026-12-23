//! Published catalogue documents live in ClickHouse. PostgreSQL owns
//! the transaction sequence, provider admission and application identities.
use super::ClickHouse;
use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;

pub(super) async fn init(db: &ClickHouse) -> Result<()> {
    db.execute(include_str!("catalog.sql"), vec![]).await?;
    db.execute("CREATE TABLE IF NOT EXISTS heya_visible (token UUID,entity_id UUID, language String,version UInt64)
        ENGINE=ReplacingMergeTree(version) ORDER BY (entity_id,language)",vec![]).await?;
    // One definition for new and migrated databases.
    db.execute(
        include_str!("schema/0005_catalog_point_lookups.sql"),
        vec![],
    )
    .await
}

pub(crate) fn localized_text(variants: &Value, language: &str, field: &str) -> Option<Value> {
    let base = language.split('-').next()?;
    let fields = variants.as_object()?;
    let (tag, row) = fields
        .iter()
        .filter(|(k, r)| {
            if !r.get(field).is_some_and(Value::is_object) {
                return false;
            }
            if k.as_str() == language || k.as_str() == base {
                return true;
            }
            let Some((lang, region)) = k.split_once('-') else {
                return false;
            };
            if lang != base {
                return false;
            }
            if language.starts_with("zh-") {
                if matches!(language, "zh-TW" | "zh-HK") {
                    matches!(region, "TW" | "HK" | "Hant" | "Hant-TW" | "Hant-HK")
                } else {
                    matches!(region, "CN" | "SG" | "Hans" | "Hans-CN" | "Hans-SG")
                }
            } else {
                region.len() == 2 && region.bytes().all(|b| b.is_ascii_uppercase())
            }
        })
        .min_by_key(|(k, _)| {
            (
                k.as_str() != language,
                k.as_str() != base,
                k.as_str() != "en-US",
                k.as_str(),
            )
        })?;
    let mut selected = row[field].clone();
    selected["language"] = Value::String(tag.clone());
    Some(selected)
}

use crate::catalog::{Tx, served};
use anyhow::{Context, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(sqlx::FromRow, serde::Deserialize, serde::Serialize)]
pub(crate) struct Row {
    pub entity_id: Uuid,
    pub language: String,
    pub revision: i64,
    pub body: String,
    pub links: String,
    pub localized: String,
    pub names: Vec<String>,
}

impl Row {
    pub(crate) fn digest(&self) -> Vec<u8> {
        let mut h = Sha256::new();
        for v in [&self.body, &self.links, &self.localized] {
            h.update(v.as_bytes());
            h.update([0]);
        }
        h.finalize().to_vec()
    }

    pub(crate) fn with_translations(&self, mut names: Vec<String>) -> Result<Vec<String>> {
        let localized: Value = serde_json::from_str(&self.localized)?;
        for entry in localized.as_object().into_iter().flat_map(|m| m.values()) {
            if let Some(title) = entry["title"]["value"].as_str() {
                names.push(title.to_lowercase());
                names.push(crate::catalog::lookup::name_key(title));
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    async fn stage(&self, conn: &mut PgConnection, db: &ClickHouse) -> Result<()> {
        let id = self.entity_id;
        let token = Uuid::new_v4();
        let body: Value = serde_json::from_str(&self.body)?;
        let links: Value = serde_json::from_str(&self.links)?;
        let providers: Vec<String> = sqlx::query_scalar(
            "SELECT provider FROM source_record WHERE entity_id=$1 AND document IS NOT NULL
             UNION SELECT provider FROM imported_source WHERE entity_id=$1 ORDER BY 1",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
        let kind = body["detail"]["kind"]
            .as_str()
            .context("missing catalog kind")?;
        let latest = links
            .as_array()
            .into_iter()
            .flatten()
            .filter(|l| {
                matches!(
                    l["relation"].as_str(),
                    Some("store_release" | "release_group")
                )
            })
            .filter_map(|l| l["date"].as_str())
            .max()
            .unwrap_or_default();
        let names = self.with_translations(self.names.clone())?;
        let mut keys = names.clone();
        keys.push(id.to_string());
        keys.extend(
            body["ids"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
                .filter_map(Value::as_str)
                .map(str::to_lowercase),
        );
        let mbid = body["ids"]["musicbrainz"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok());
        let version = enqueue(conn, id, &self.language, token).await?;
        let doc = json!({"token":token,"entity_id":id,"kind":kind,"language":self.language,
            "revision":self.revision,"version":version,"deleted":0,"title":body["title"],
            "date":body["date"].as_str().unwrap_or_default(),"latest_release":latest,
            "body":self.body,"links":self.links,"localized":self.localized,
            "names":names,"providers":providers,"genres":body["genres"],"mbid":mbid,"search_text":keys.join("\n")});
        db.execute(
            "INSERT INTO heya_catalog_docs FORMAT JSONEachRow",
            serde_json::to_vec(&doc)?,
        )
        .await?;
        let observed=db.query("SELECT hex(SHA256(concat(body,char(0),links,char(0),localized,char(0)))) FROM heya_catalog_docs WHERE entity_id={id:UUID} AND token={token:UUID}",&[("id",&id.to_string()),("token",&token.to_string())],vec![]).await?;
        ensure!(
            observed
                .trim()
                .eq_ignore_ascii_case(&hex::encode(self.digest())),
            "ClickHouse catalog verification failed"
        );
        Ok(())
    }
}

pub(crate) async fn reindex_names(pool: &PgPool) -> Result<u64> {
    if served::ON {
        return served::backfill(pool).await;
    }
    let db = ClickHouse::connect()?;
    let mut after = (Uuid::nil(), String::new());
    let mut changed = 0;
    loop {
        drain(pool).await?;
        let page = db
            .query(
                "SELECT entity_id,language,revision,body,links,localized,names FROM heya_catalog
             WHERE (entity_id,language)>({id:UUID},{lang:String})
             ORDER BY entity_id,language LIMIT 64
             SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow",
                &[("id", &after.0.to_string()), ("lang", &after.1)],
                vec![],
            )
            .await?;
        if page.is_empty() {
            return Ok(changed);
        }
        for line in page.lines() {
            let mut row: Row = serde_json::from_str(line)?;
            after = (row.entity_id, row.language.clone());
            let body: Value = serde_json::from_str(&row.body)?;
            let title = body["title"].as_str().context("missing title")?;
            let aliases: Vec<String> =
                serde_json::from_value(body.get("aliases").cloned().unwrap_or(json!([])))?;
            let names = crate::catalog::search_names(title, &aliases);
            if row.with_translations(names.clone())? == row.names {
                continue;
            }
            let mut tx = pool.begin().await?;
            let current = sqlx::query("SELECT 1 FROM projection WHERE entity_id=$1 AND language=$2 AND revision=$3 AND catalog_digest=$4 FOR UPDATE")
                .bind(row.entity_id).bind(&row.language).bind(row.revision).bind(row.digest())
                .fetch_optional(&mut *tx).await?;
            if current.is_some() {
                row.names = names;
                row.stage(&mut tx, &db).await?;
                changed += 1;
            }
            tx.commit().await?;
        }
    }
}

async fn enqueue(conn: &mut PgConnection, id: Uuid, language: &str, token: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO catalog_delivery(entity_id,language,token) VALUES($1,$2,$3) RETURNING version",
    )
    .bind(id)
    .bind(language)
    .bind(token)
    .fetch_one(conn)
    .await?)
}

pub(crate) async fn withdraw(conn: &mut PgConnection, id: Uuid, language: &str) -> Result<()> {
    if served::ON {
        return served::withdraw(conn, id, language).await;
    }
    if super::catalog_enabled() {
        // A visibility token with no document is a tombstone.
        enqueue(conn, id, language, Uuid::new_v4()).await?;
    }
    Ok(())
}

pub(crate) async fn publish(
    tx: &mut Tx<'_>,
    record: &crate::catalog::model::Record,
    links: &[crate::catalog::model::Link],
    names: Vec<String>,
) -> Result<Option<i64>> {
    if served::ON {
        return served::publish(tx, record, links).await;
    }
    let id = record.id;
    let localized = super::evidence::translations(tx, id, &record.language).await?;
    let mut row = Row {
        entity_id: id,
        language: record.language.clone(),
        revision: 0,
        body: serde_json::to_string(&serde_json::to_value(record)?)?,
        links: serde_json::to_string(&serde_json::to_value(links)?)?,
        localized: serde_json::to_string(&localized)?,
        names,
    };
    let revision:Option<i64>=sqlx::query_scalar(
        "INSERT INTO projection(entity_id,language,revision,body,links,names,catalog_digest)
         VALUES($1,$2,1,$3,'[]','{}',$4)
         ON CONFLICT(entity_id,language) DO UPDATE SET revision=projection.revision+1,
            body=excluded.body,links='[]',localized='{}',names='{}',catalog_digest=excluded.catalog_digest
         WHERE projection.catalog_digest IS DISTINCT FROM excluded.catalog_digest RETURNING revision")
        .bind(id).bind(&row.language).bind(json!({"ids":record.ids})).bind(row.digest()).fetch_optional(&mut **tx).await?;
    if let Some(n) = revision {
        row.revision = n;
        row.stage(tx, &ClickHouse::connect()?).await?;
    }
    Ok(revision)
}

// The outbox holds only identifiers. Retrying an interrupted delivery sends
// the same token/version. ClickHouse resolves concurrent retries by version.
pub(crate) async fn drain(pool: &PgPool) -> Result<()> {
    deliver(pool, None).await
}

/// Deliver what waits for one record, so that a read sees what was just
/// published without first sending what everybody else has waiting.
pub(crate) async fn drain_record(pool: &PgPool, id: Uuid) -> Result<()> {
    deliver(pool, Some(id)).await
}

async fn deliver(pool: &PgPool, only: Option<Uuid>) -> Result<()> {
    if !super::catalog_enabled() || served::ON {
        return Ok(());
    }
    loop {
        let rows: Vec<(i64, Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT version,token,entity_id,language FROM catalog_delivery
             WHERE $1::uuid IS NULL OR entity_id=$1 ORDER BY version LIMIT 256",
        )
        .bind(only)
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        // A short batch held all that waited. What arrives meanwhile is sent
        // by whoever committed it.
        let last = rows.len() < 256;
        let mut data = Vec::new();
        let mut tokens = Vec::new();
        for (version, token, id, language) in rows {
            serde_json::to_writer(
                &mut data,
                &json!({"version":version,"token":token,"entity_id":id,"language":language}),
            )?;
            data.push(b'\n');
            tokens.push(token);
        }
        ClickHouse::connect()?
            .execute("INSERT INTO heya_visible FORMAT JSONEachRow", data)
            .await?;
        sqlx::query("DELETE FROM catalog_delivery WHERE token=ANY($1)")
            .bind(tokens)
            .execute(pool)
            .await?;
        if last {
            return Ok(());
        }
    }
}

pub(crate) async fn documents(db: &ClickHouse, ids: &[Uuid]) -> Result<Vec<Row>> {
    if served::ON {
        return served::documents(ids).await;
    }
    stored(db, ids).await
}

/// The saved ClickHouse documents.
pub(crate) async fn stored(db: &ClickHouse, ids: &[Uuid]) -> Result<Vec<Row>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for page in ids.chunks(256) {
        let keys = page
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        let text=db.query(&format!("SELECT entity_id,language,revision,body,links,localized,names FROM heya_catalog
            WHERE entity_id IN ({keys}) AND deleted=0 SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow"),&[],vec![]).await?;
        result.extend(
            text.lines()
                .map(serde_json::from_str::<Row>)
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(result)
}

pub(crate) async fn edition(id: Uuid, lang: &str) -> Result<Option<Row>> {
    let rows = documents(&ClickHouse::connect()?, &[id]).await?;
    Ok(rows.into_iter().min_by_key(|r| {
        (
            r.language != lang,
            r.language != "und",
            r.language != "en-US",
            r.language.clone(),
        )
    }))
}

pub(crate) async fn scoped(pool: &PgPool, rows: Vec<Row>) -> sqlx::Result<Tx<'static>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT length(set_config('heya.documents',$1,true)),set_config('search_path','heya_read,public',true)")
        .bind(serde_json::to_string(&rows).map_err(|e|sqlx::Error::Protocol(e.to_string()))?)
        .execute(&mut *tx).await?;
    Ok(tx)
}

pub(crate) async fn scope(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<Tx<'static>> {
    if !super::catalog_enabled() {
        return pool.begin().await;
    }
    let db = ClickHouse::connect().map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    let rows = documents(&db, ids)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    scoped(pool, rows).await
}

/// Return only the edge being checked plus the parent's title. A large cast
/// list or discography should never cross the wire to verify one reference.
pub(crate) async fn linked_scope(
    pool: &PgPool,
    owners: &[Uuid],
    targets: &[Uuid],
) -> Result<Tx<'static>> {
    if !super::catalog_enabled() {
        return Ok(pool.begin().await?);
    }
    if served::ON {
        return served::linked_scope(pool, owners, targets).await;
    }
    let db = ClickHouse::connect()?;
    let wanted = targets
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",");
    let mut rows = Vec::new();
    for page in owners.chunks(256) {
        let keys = page
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        let response = db
            .query(
                &format!(
                    "SELECT entity_id,language,revision,toJSONString(map('title',title)) AS body,
                concat('[',arrayStringConcat(arrayFilter(l ->
                    JSONExtractString(l,'entity_id') IN ({wanted}),
                    JSONExtractArrayRaw(p.links)),','),']') AS links,
                '{{}}' AS localized,[] AS names
             FROM heya_catalog p WHERE entity_id IN ({keys}) AND deleted=0
             SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow"
                ),
                &[],
                vec![],
            )
            .await?;
        for line in response.lines() {
            rows.push(serde_json::from_str(line)?)
        }
    }
    Ok(scoped(pool, rows).await?)
}

pub(crate) async fn family_scope(pool: &PgPool, id: Uuid) -> sqlx::Result<Tx<'static>> {
    related_scope(pool, id, 3, None).await
}

/// An artist and its releases. Their tracks and the other artists that are
/// linked can be thousands more.
pub(crate) async fn direct_scope(pool: &PgPool, id: Uuid) -> sqlx::Result<Tx<'static>> {
    related_scope(pool, id, 1, Some(&["release", "release_group"])).await
}

async fn related_scope(
    pool: &PgPool,
    id: Uuid,
    depth: i32,
    kinds: Option<&[&str]>,
) -> sqlx::Result<Tx<'static>> {
    if !super::catalog_enabled() {
        return pool.begin().await;
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "WITH RECURSIVE family(id,depth) AS (SELECT $1::uuid,0 UNION
            SELECT n.id,f.depth+1 FROM family f CROSS JOIN LATERAL
            (SELECT target AS id FROM dependency WHERE source=f.id UNION
             SELECT source FROM dependency WHERE target=f.id) n WHERE depth<$2)
         SELECT DISTINCT f.id FROM family f JOIN projection p ON p.entity_id=f.id
           JOIN entity e ON e.id=f.id
         WHERE $3::text[] IS NULL OR f.id=$1 OR e.kind=ANY($3) LIMIT 4001",
    )
    .bind(id)
    .bind(depth)
    .bind(kinds)
    .fetch_all(pool)
    .await?;
    if ids.len() > 4000 {
        return Err(sqlx::Error::Protocol(
            "catalog relationship scope too large".into(),
        ));
    }
    scope(pool, &ids).await
}

// A mapped season can depend on a native season saved earlier in this
// transaction. Resolve its pending token before the last published edition.
pub(crate) async fn transaction_links(
    conn: &mut PgConnection,
    id: Uuid,
    language: &str,
) -> Result<Option<Vec<crate::catalog::model::Link>>> {
    if served::ON {
        return served::links(conn, id, language).await;
    }
    let pending:Option<Uuid>=sqlx::query_scalar("SELECT token FROM catalog_delivery WHERE entity_id=$1 AND language=$2 ORDER BY version DESC LIMIT 1")
        .bind(id).bind(language).fetch_optional(conn).await?;
    if let Some(token) = pending {
        let docs=ClickHouse::connect()?.query("SELECT links FROM heya_catalog_docs WHERE token={token:UUID} AND entity_id={id:UUID} FORMAT RawBLOB",
            &[("id",&id.to_string()),("token",&token.to_string())],vec![]).await?;
        if !docs.is_empty() {
            return Ok(Some(serde_json::from_str(&docs)?));
        }
    }
    edition(id, language)
        .await?
        .map(|row| serde_json::from_str(&row.links))
        .transpose()
        .map_err(Into::into)
}

pub(crate) async fn ensure_delivery(pool: &PgPool) -> sqlx::Result<()> {
    drain(pool)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))
}

pub(crate) async fn check_mode(pool: &PgPool, command: &crate::cli::Command) -> Result<()> {
    use crate::cli::Command;
    let state: String = sqlx::query_scalar("SELECT catalog_storage FROM service_identity")
        .fetch_one(pool)
        .await?;
    let requested =
        std::env::var("HEYA_METADATA_CATALOG_STORAGE").unwrap_or_else(|_| "postgres".into());
    ensure!(
        matches!(requested.as_str(), "postgres" | "clickhouse"),
        "invalid HEYA_METADATA_CATALOG_STORAGE"
    );
    if let Ok(storage) = std::env::var("HEYA_METADATA_MUSICBRAINZ_STORAGE") {
        ensure!(
            matches!(storage.as_str(), "postgres" | "clickhouse"),
            "invalid HEYA_METADATA_MUSICBRAINZ_STORAGE"
        );
        ensure!(
            requested != "clickhouse" || storage == "clickhouse",
            "the ClickHouse catalog requires a ClickHouse mirror"
        );
    }
    if requested == "clickhouse" {
        ensure!(
            !matches!(
                command,
                Command::Archive(super::Command::Restore | super::Command::Backfill { .. })
            ),
            "restore and backfill are only available for the legacy provider archive"
        );
    }
    if requested == state {
        return Ok(());
    }
    if requested == "clickhouse"
        && matches!(
            command,
            Command::Archive(super::Command::Init | super::Command::Enable)
        )
    {
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM projection)
            AND NOT EXISTS(SELECT FROM source_record) AND NOT EXISTS(SELECT FROM imported_source)
            AND NOT EXISTS(SELECT FROM anidb_title) AND to_regnamespace('mb_index') IS NULL",
        )
        .fetch_one(pool)
        .await?;
        ensure!(
            empty,
            "ClickHouse catalog storage requires a fresh database"
        );
        return Ok(());
    }
    anyhow::bail!(
        "catalog storage is {state}, requested {requested}. Check HEYA_METADATA_CATALOG_STORAGE and run archive enable on an empty database"
    )
}
