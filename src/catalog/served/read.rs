//! What tiles and search results show, read from the typed tables for the
//! records of one page. Nothing of it is stored a second time.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use serde_json::json;
use sqlx::types::Json;
use uuid::Uuid;

use super::{pool, rows::choose_art};
use crate::catalog::{facts::image_id, model::Image};

/// The sources of records, each with the key that its facts are under.
pub(crate) const SOURCES: &str = "(SELECT entity_id,source_key,provider,language,external \
     FROM source_record WHERE document IS NOT NULL UNION ALL \
     SELECT entity_id,source_key,provider,'und',external FROM imported_source)";

#[derive(sqlx::FromRow)]
struct Art {
    entity_id: Uuid,
    source: String,
    category: String,
    language: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    likes: Option<i32>,
    image_id: Option<String>,
    path: String,
    thumbnail: Option<String>,
}

/// The images that a tile of each record chooses from, in one statement.
pub(crate) async fn art(ids: &[Uuid]) -> Result<HashMap<Uuid, Vec<Image>>> {
    let rows: Vec<Art> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.entity_id,w.name AS source,c.name AS category,l.name AS language,a.width,
             a.height,a.likes,a.image_id,a.path,a.thumbnail
         FROM {SOURCES} s
         JOIN artwork a ON a.source=s.source_key AND a.slot=0
         JOIN word w ON w.id=a.image_source
         JOIN image_category c ON c.id=a.category
         LEFT JOIN language l ON l.id=a.language
         WHERE s.entity_id=ANY($1)
         ORDER BY s.entity_id,s.provider,s.language,s.external,a.position"
    )))
    .bind(ids)
    .fetch_all(pool()?)
    .await?;
    let number = |v: Option<i32>| v.and_then(|v| u32::try_from(v).ok());
    let mut all: HashMap<Uuid, Vec<Image>> = HashMap::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let id = row
            .image_id
            .unwrap_or_else(|| image_id(&row.source, &row.category, &row.path));
        if !seen.insert((row.entity_id, id.clone())) {
            continue;
        }
        all.entry(row.entity_id).or_default().push(Image {
            id,
            source: row.source,
            category: row.category,
            path: row.path,
            thumbnail: row.thumbnail,
            language: row.language,
            width: number(row.width),
            height: number(row.height),
            likes: number(row.likes),
        });
    }
    for images in all.values_mut() {
        *images = choose_art(images).into_iter().cloned().collect();
    }
    Ok(all)
}

#[derive(sqlx::FromRow)]
pub(crate) struct Title {
    pub entity_id: Uuid,
    pub language: String,
    pub tag: String,
    pub title: String,
    pub source: String,
}

/// The titles in other languages of these editions, one for each language tag,
/// by the same order as `translations`.
pub(crate) async fn titles(editions: &[(Uuid, String)]) -> Result<Vec<Title>> {
    let wanted: Vec<_> = editions
        .iter()
        .map(|(id, language)| json!({"entity_id": id, "language": language}))
        .collect();
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH wanted AS (
            SELECT * FROM jsonb_to_recordset($1) AS r(entity_id uuid,language text)
         ), offers AS (
            SELECT w.entity_id,w.language,s.provider,s.language AS asked,s.external,t.value,
                replace(CASE t.kind WHEN 3 THEN l.name WHEN 0 THEN s.language ELSE o.name END,
                    '_','-') AS tag,
                CASE t.kind WHEN 0 THEN 0 WHEN 3 THEN 1 ELSE 2 END AS priority
            FROM wanted w
            JOIN {SOURCES} s ON s.entity_id=w.entity_id
                AND s.provider IN ('tmdb','tvdb','lastfm','discogs','tvmaze','musicbrainz')
            JOIN title t ON t.source=s.source_key AND t.kind IN (0,1,3)
            LEFT JOIN language l ON l.id=t.language
            LEFT JOIN movie m ON m.source=s.source_key AND t.kind=1
            LEFT JOIN series e ON e.source=s.source_key AND t.kind=1
            LEFT JOIN language o ON o.id=coalesce(m.original_language,e.original_language)
         )
         SELECT DISTINCT ON (entity_id,language,tag) entity_id,language,tag,value AS title,
             provider AS source
         FROM offers
         WHERE tag<>'und' AND tag ~ '^[A-Za-z]{{2,3}}(-[A-Za-z]{{2,4}}){{0,2}}$' AND btrim(value)<>''
         ORDER BY entity_id,language,tag,(asked=language) DESC,priority,
             CASE provider WHEN 'tmdb' THEN 0 WHEN 'musicbrainz' THEN 0 ELSE 1 END,
             provider,asked,external,value"
    )))
    .bind(Json(wanted))
    .fetch_all(pool()?)
    .await?)
}
