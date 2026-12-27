//! Series of albums, such as "Dream Dance", from the MusicBrainz copy.
use std::collections::BTreeMap;

use anyhow::Result;
use heya_metadata_api::{AlbumSeries, SeriesAlbum};
use sqlx::PgPool;
use uuid::Uuid;

/// MusicBrainz also has series such as "500 Greatest Albums of All Time" and
/// the nominees of a prize. Those only name albums. In a real one at least half
/// of the albums begin with its name, have different titles, and some have a
/// number.
const SERIES: &str = "WITH types AS MATERIALIZED (
  SELECT id FROM link_types WHERE to_kind='series' AND from_kind IN ('album','release') AND name='part of'
), hit AS MATERIALIZED (
  SELECT DISTINCT l.to_id FROM items i JOIN links l ON l.from_id=i.id
  WHERE i.uuid=ANY($1) AND i.kind IN ('album','release') AND l.type_id IN (SELECT id FROM types)
), named AS MATERIALIZED (
  SELECT s.id,s.uuid,s.title,regexp_replace(lower(normalize(s.title,NFKC)),'[^[:alnum:]]','','g') AS name
  FROM hit JOIN items s ON s.id=hit.to_id
), member AS MATERIALIZED (
  SELECT s.uuid AS series,s.title AS series_title,m.uuid,m.kind='release' AS release,m.title,
         nullif(substring(m.date::text FROM '^[0-9]{4}')::integer,0) AS year,
         d.attribute_values[1] AS number,l.to_position,d.ordering,l.id,
         starts_with(regexp_replace(lower(normalize(m.title,NFKC)),'[^[:alnum:]]','','g'),s.name) AS own
  FROM named s JOIN links l ON l.to_id=s.id AND l.type_id IN (SELECT id FROM types)
  JOIN items m ON m.id=l.from_id LEFT JOIN link_details d ON d.link_id=l.id
  WHERE s.name<>''
), real AS (
  SELECT series FROM member GROUP BY series
  HAVING count(*) FILTER (WHERE own)*2>=count(*) AND count(DISTINCT lower(title))*2>=count(*)
     AND count(DISTINCT number)>2
)
SELECT series,series_title,uuid,release,title,year,number FROM member JOIN real USING (series)
ORDER BY series,to_position,ordering,id";

type Row = (
    Uuid,
    String,
    Uuid,
    bool,
    String,
    Option<i32>,
    Option<String>,
);

pub(crate) async fn read(pool: &PgPool, albums: &[Uuid]) -> Result<Vec<AlbumSeries>> {
    let rows: Vec<Row> = sqlx::query_as(SERIES).bind(albums).fetch_all(pool).await?;
    let mut all = BTreeMap::<Uuid, AlbumSeries>::new();
    for (series, name, id, release, title, year, number) in rows {
        all.entry(series)
            .or_insert_with(|| AlbumSeries {
                id: series,
                title: name,
                albums: Vec::new(),
            })
            .albums
            .push(SeriesAlbum {
                id,
                release,
                title,
                year,
                number,
            });
    }
    Ok(all.into_values().collect())
}
