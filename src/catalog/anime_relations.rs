//! The series, films and OVAs that belong to the anime of a list.

use std::collections::HashMap;

use anyhow::Result;
use heya_metadata_api::{AnimeRecord, AnimeRelations, RelatedAnime};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Row {
    of: Uuid,
    relation: String,
    id: Uuid,
    kind: String,
    format: Option<String>,
    title: String,
    date: Option<String>,
    poster: Option<String>,
    record: Option<Uuid>,
    record_kind: Option<String>,
    record_title: Option<String>,
    season: Option<i32>,
    record_poster: Option<String>,
}

/// AniDB and AniList often name the same relation, which counts once here.
const RELATED: &str = "
SELECT w.uuid AS of,r.relation,i.uuid AS id,i.kind::text AS kind,f.name AS format,i.title,i.date,
  a.url AS poster,o.uuid AS record,o.kind::text AS record_kind,o.title AS record_title,
  k.position AS season,coalesce(sa.url,oa.url) AS record_poster
FROM items w
JOIN LATERAL (SELECT DISTINCT other_id,substr(type,9) AS relation FROM relations
  WHERE item_id=w.id AND type LIKE 'related:%') r ON true
JOIN items i ON i.id=r.other_id
LEFT JOIN shows s ON s.item_id=i.id
LEFT JOIN terms f ON f.id=s.format_id
LEFT JOIN artwork a ON a.id=i.image_id
LEFT JOIN relations k ON k.item_id=i.id AND k.type='entry_of'
LEFT JOIN items o ON o.id=k.other_id
LEFT JOIN artwork oa ON oa.id=o.image_id
LEFT JOIN seasons sn ON sn.show_id=o.id AND sn.number=k.position
LEFT JOIN items si ON si.id=sn.item_id
LEFT JOIN artwork sa ON sa.id=si.image_id
WHERE w.uuid=ANY($1)
ORDER BY w.id,i.date NULLS LAST,i.id,r.relation";

pub(crate) async fn read(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<AnimeRelations>> {
    let rows: Vec<Row> = sqlx::query_as(RELATED).bind(ids).fetch_all(pool).await?;
    let mut found: Vec<AnimeRelations> = Vec::new();
    let mut places = HashMap::new();
    for row in rows {
        let place = *places.entry(row.of).or_insert_with(|| {
            found.push(AnimeRelations {
                id: row.of,
                related: Vec::new(),
            });
            found.len() - 1
        });
        found[place].related.push(RelatedAnime {
            id: row.id,
            relation: row.relation,
            kind: row.kind,
            format: row.format,
            title: row.title,
            date: row.date,
            poster: row.poster,
            record: row.record.zip(row.record_kind).zip(row.record_title).map(
                |((id, kind), title)| AnimeRecord {
                    id,
                    kind,
                    title,
                    season: row.season,
                    poster: row.record_poster,
                },
            ),
        });
    }
    Ok(found)
}
