//! Verified provider snapshots. Only a committed PostgreSQL pointer makes an
//! observation current. Each write gets a new ID, even on a job retry.
use super::{ClickHouse, documents, read, read_table};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, types::Json};
use std::future::Future;
use uuid::Uuid;

#[derive(sqlx::FromRow, Serialize)]
struct Observation {
    id: Uuid,
    entity_id: Uuid,
    provider: String,
    kind: String,
    external: String,
    language: String,
    revision: i64,
    observed: i64,
    body: String,
    #[serde(skip)]
    movie: Option<String>,
}

impl Observation {
    /// The checksums to point at, known before anything is sent. The text is
    /// kept, for the rebuild that follows in this publication.
    fn checksums(&self) -> (Vec<u8>, Option<Vec<u8>>) {
        let hash = Sha256::digest(self.body.as_bytes()).to_vec();
        super::keep(
            "heya_evidence",
            self.id,
            hash.clone(),
            self.body.as_str().into(),
        );
        let movie = self.movie.as_ref();
        (hash, movie.map(|m| Sha256::digest(m.as_bytes()).to_vec()))
    }

    /// Send the observation and read it back.
    async fn write(&self, db: &ClickHouse) -> Result<()> {
        let hash = Sha256::digest(self.body.as_bytes()).to_vec();
        db.execute(
            "INSERT INTO heya_evidence (id,entity_id,provider,kind,external,language,revision,observed,body) FORMAT JSONEachRow",
            serde_json::to_vec(self)?,
        ).await?;
        read(db, &[(self.id, hash.clone())]).await?;
        if let Some(movie) = &self.movie {
            let sha = Sha256::digest(movie.as_bytes()).to_vec();
            db.execute(
                "INSERT INTO heya_movie FORMAT JSONCompactEachRow",
                serde_json::to_vec(&(self.id, movie))?,
            )
            .await?;
            read_table(db, &[(self.id, sha)], "heya_movie").await?;
        }
        Ok(())
    }
}

pub(crate) async fn movie(id: Uuid, hash: Vec<u8>) -> Result<crate::movies::Movie> {
    super::decode(&[(id, hash)], "heya_movie")
        .await?
        .remove(&id)
        .context("missing movie response")
}

// Keep the legacy revision tied to the API response. Changes to normalized
// facts alone can change the catalog without invalidating the movie ETag.
//
// The pointer moves here, and what is returned sends and verifies what it points
// at. The transaction must not commit until that has succeeded.
pub(crate) async fn publish(
    conn: &mut PgConnection,
    generation: Uuid,
    entity: Uuid,
    facts: &Value,
    movie: Option<&Value>,
    digest: &[u8],
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let row:Observation=sqlx::query_as(
        "SELECT gen_random_uuid() AS id, $2 AS entity_id, provider,kind,external,language,
            revision + (CASE WHEN $4::jsonb IS NULL THEN digest IS DISTINCT FROM $5
                ELSE movie_sha IS DISTINCT FROM sha256(convert_to($4::jsonb::text,'UTF8')) END)::integer AS revision,
            (extract(epoch FROM now())*1000000)::bigint AS observed,
            $3::jsonb::text AS body,$4::jsonb::text AS movie
         FROM source_record WHERE generation=$1")
        .bind(generation).bind(entity).bind(Json(facts)).bind(movie.map(Json)).bind(digest)
        .fetch_one(&mut *conn).await?;
    let db = ClickHouse::connect()?;
    let (sha, movie_sha) = row.checksums();
    let changed = sqlx::query(
        "UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,checked_at=now(),
            fresh_until=now()+interval '24 hours',revision=$2,entity_id=$3,digest=$4,
            document=CASE WHEN $7::bytea IS NULL THEN source_marker($8) ELSE '{}'::jsonb END,
            facts=CASE WHEN $7 IS NOT NULL THEN source_marker($8) END,
            archive_id=$5,archive_sha=$6,movie_sha=$7
         WHERE generation=$1 AND lease_until>clock_timestamp() AND deadline>clock_timestamp()",
    )
    .bind(generation)
    .bind(row.revision)
    .bind(entity)
    .bind(digest)
    .bind(row.id)
    .bind(sha)
    .bind(movie_sha)
    .bind(Json(facts))
    .execute(&mut *conn)
    .await?;
    ensure!(changed.rows_affected() == 1, "lost generation");
    Ok(async move { row.write(&db).await })
}

pub(crate) async fn import(
    conn: &mut PgConnection,
    entity: Uuid,
    source: &str,
    external: &str,
    facts: &crate::catalog::model::Facts,
) -> Result<()> {
    let row:Option<Observation>=sqlx::query_as(
        "SELECT gen_random_uuid() AS id,e.id AS entity_id,$2 AS provider,e.kind,$3 AS external,'und' AS language,
            coalesce(i.revision,0)+1 AS revision,(extract(epoch FROM now())*1000000)::bigint AS observed,
            $4::jsonb::text AS body,NULL::text AS movie
         FROM entity e LEFT JOIN imported_source i ON i.entity_id=e.id AND i.provider=$2 AND i.external=$3
         WHERE e.id=$1 AND i.archive_sha
             IS DISTINCT FROM sha256(convert_to($4::jsonb::text,'UTF8'))")
        .bind(entity).bind(source).bind(external).bind(Json(facts)).fetch_optional(&mut *conn).await?;
    let Some(row) = row else { return Ok(()) };
    let (sha, _) = row.checksums();
    row.write(&ClickHouse::connect()?).await?;
    sqlx::query(
        "INSERT INTO imported_source(entity_id,provider,external,facts,archive_id,archive_sha,revision)
         VALUES($1,$2,$3,import_marker($4,$2),$5,$6,$7)
         ON CONFLICT(entity_id,provider,external) DO UPDATE SET facts=excluded.facts,
           archive_id=excluded.archive_id,archive_sha=excluded.archive_sha,
           revision=excluded.revision,imported_at=now()")
        .bind(entity).bind(source).bind(external).bind(Json(facts)).bind(row.id).bind(sha)
        .bind(row.revision).execute(conn).await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct TextSource {
    provider: String,
    language: String,
    external: String,
    local: Option<Value>,
    archive_id: Option<Uuid>,
    archive_sha: Option<Vec<u8>>,
}

async fn texts(rows: Vec<TextSource>) -> Result<Vec<Value>> {
    let refs: Vec<_> = rows
        .iter()
        .filter_map(|s| s.archive_id.zip(s.archive_sha.clone()))
        .collect();
    let mut docs = documents::<Value>(&refs).await?;
    let mut result = Vec::new();
    for row in rows {
        let mut f = row
            .local
            .or_else(|| row.archive_id.and_then(|id| docs.remove(&id)))
            .context("missing observation")?;
        let original = f.pointer("/detail/data/original_language").cloned();
        if let Some(fields) = f.as_object_mut() {
            fields.retain(|name, _| {
                matches!(
                    name.as_str(),
                    "titles" | "descriptions" | "title" | "original_title"
                )
            });
            if let Some(language) = original {
                fields.insert(
                    "detail".into(),
                    json!({"data":{"original_language":language}}),
                );
            }
        }
        result.push(
            json!({"provider":row.provider,"language":row.language,"external":row.external,"f":f}),
        );
    }
    Ok(result)
}

pub(crate) async fn translations(
    conn: &mut PgConnection,
    id: Uuid,
    language: &str,
) -> Result<Value> {
    let rows:Vec<TextSource>=sqlx::query_as(
        "SELECT provider,language,external,CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END AS local,
                archive_id,archive_sha FROM source_record WHERE entity_id=$1 AND document IS NOT NULL
            AND (provider IN ('tmdb','tvdb','lastfm','discogs','tvmaze','wikidata') OR
                (provider='musicbrainz' AND external NOT LIKE '%/%'))")
        .bind(id).fetch_all(&mut *conn).await?;
    let docs = texts(rows).await?;
    Ok(sqlx::query_scalar(include_str!("translations.sql"))
        .bind(Json(docs))
        .bind(language)
        .fetch_one(conn)
        .await?)
}

pub(crate) async fn biography(pool: &PgPool, id: Uuid) -> Result<Option<String>> {
    let rows:Vec<TextSource>=sqlx::query_as(
        "SELECT provider,language,external,CASE WHEN NOT $2 OR archive_id IS NULL THEN document END AS local,
             CASE WHEN $2 THEN archive_id END AS archive_id,archive_sha FROM source_record WHERE entity_id=$1 AND provider IN ('discogs','lastfm')
             AND document IS NOT NULL ORDER BY (provider='lastfm') DESC")
        .bind(id).bind(super::catalog_enabled()).fetch_all(pool).await?;
    Ok(texts(rows).await?.iter().find_map(|s| {
        let bio = &s["f"]["descriptions"];
        bio["en"]
            .as_str()
            .or_else(|| bio["und"].as_str())
            .map(str::to_owned)
    }))
}
