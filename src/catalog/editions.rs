//! The saved editions of an album with their songs, for a media server that
//! looks for the one its files are. Stored data only: nothing is queued, looked
//! up or fetched.
use anyhow::Result;
use heya_metadata_api::{EDITIONS, EditionSong, ReleaseEdition, ReleaseEditions};
use sqlx::{FromRow, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

/// The editions of a release or release group: the release itself, the releases
/// of its group, and releases of the same artist with the same title. When
/// there are too many, those with a song count closest to `songs` are kept.
/// None for any other ID.
const EDITIONS_SQL: &str = "
WITH bound AS (
    SELECT i.id, i.title, i.kind::text AS kind, r.album_id,
           coalesce(r.artist_credit_id, a.artist_credit_id) AS credit
    FROM items i
    LEFT JOIN releases r ON r.item_id=i.id
    LEFT JOIN albums a ON a.item_id=i.id
    WHERE i.uuid=$1 AND i.kind IN ('release','album')
),
artist AS (
    SELECT n.artist_id FROM bound b
    JOIN artist_credit_names n ON n.artist_credit_id=b.credit AND n.position=0
),
found AS (
    SELECT b.id FROM bound b WHERE b.kind='release'
    UNION
    SELECT r.item_id FROM bound b
    JOIN releases r ON r.album_id=coalesce(b.album_id, CASE b.kind WHEN 'album' THEN b.id END)
    UNION
    SELECT r.item_id FROM artist x
    JOIN artist_credit_names n ON n.artist_id=x.artist_id AND n.position=0
    JOIN releases r ON r.artist_credit_id=n.artist_credit_id
    JOIN items i ON i.id=r.item_id
    JOIN bound b ON fold(i.title)=fold(b.title)
),
counted AS (
    SELECT f.id,
        greatest((SELECT count(*) FROM tracks t WHERE t.release_id=f.id),
                 (SELECT count(*) FROM relations l
                  WHERE l.item_id=f.id AND l.type='store_track')) AS songs
    FROM found f
)
SELECT c.id AS item_id, i.uuid AS id, g.uuid AS \"group\", i.title, i.date,
       status.name AS status, country.code AS country, r.barcode,
       label.catalog_number, label.title AS label,
       (SELECT t.name FROM discs d JOIN terms t ON t.id=d.format_id
        WHERE d.release_id=c.id ORDER BY d.position LIMIT 1) AS media,
       (SELECT min(x.value) FROM external_ids x
        WHERE x.item_id=c.id AND x.provider='deezer') AS deezer,
       (SELECT min(x.value) FROM external_ids x
        WHERE x.item_id=c.id AND x.provider='apple') AS apple,
       count(*) OVER () AS total
FROM counted c
JOIN items i ON i.id=c.id
JOIN releases r ON r.item_id=c.id
LEFT JOIN items g ON g.id=r.album_id
LEFT JOIN terms status ON status.id=r.status_id
LEFT JOIN terms country ON country.id=r.country_id
LEFT JOIN LATERAL (
    SELECT l.catalog_number, n.title FROM release_labels l
    JOIN items n ON n.id=l.label_id WHERE l.release_id=c.id
    ORDER BY l.position LIMIT 1
) label ON true
WHERE c.songs>0
ORDER BY abs(c.songs-$2), i.date NULLS LAST, i.uuid
LIMIT $3";

/// The songs of releases: their tracks, and for a store release without any,
/// the songs that the store listed.
const SONGS_SQL: &str = "
SELECT t.release_id AS item_id, coalesce(t.title, i.title) AS title,
       d.position::int4 AS disc, t.position::int4 AS position,
       coalesce(t.length_ms, s.length_ms)::int8 AS duration_ms
FROM tracks t
JOIN discs d ON d.id=t.disc_id
JOIN items i ON i.id=t.song_id
LEFT JOIN songs s ON s.item_id=t.song_id
WHERE t.release_id=ANY($1)
UNION ALL
SELECT l.item_id, i.title, 1, l.position::int4, s.length_ms::int8
FROM relations l
JOIN items i ON i.id=l.other_id
LEFT JOIN songs s ON s.item_id=l.other_id
WHERE l.item_id=ANY($1) AND l.type='store_track'
  AND NOT EXISTS (SELECT FROM tracks t WHERE t.release_id=l.item_id)
ORDER BY 1, 3, 4";

#[derive(FromRow)]
struct Found {
    item_id: i32,
    id: Uuid,
    group: Option<Uuid>,
    title: String,
    date: Option<String>,
    status: Option<String>,
    country: Option<String>,
    barcode: Option<String>,
    catalog_number: Option<String>,
    label: Option<String>,
    media: Option<String>,
    deezer: Option<String>,
    apple: Option<String>,
    total: i64,
}

pub(crate) async fn read(pool: &PgPool, id: Uuid, songs: i64) -> Result<ReleaseEditions> {
    let found: Vec<Found> = sqlx::query_as(EDITIONS_SQL)
        .bind(id)
        .bind(songs.clamp(0, 10_000))
        .bind(EDITIONS as i64)
        .fetch_all(pool)
        .await?;
    let more = found.first().is_some_and(|f| f.total > EDITIONS as i64);
    let ids: Vec<i32> = found.iter().map(|f| f.item_id).collect();
    let rows: Vec<(i32, String, i32, i32, Option<i64>)> =
        sqlx::query_as(SONGS_SQL).bind(&ids).fetch_all(pool).await?;
    let mut listed: HashMap<i32, Vec<EditionSong>> = HashMap::new();
    for (item, title, disc, position, duration_ms) in rows {
        listed.entry(item).or_default().push(EditionSong {
            title,
            disc: disc.max(0) as u32,
            position: position.max(0) as u32,
            duration_ms: duration_ms.filter(|ms| *ms > 0),
        });
    }
    let editions = found
        .into_iter()
        .map(|f| ReleaseEdition {
            songs: listed.remove(&f.item_id).unwrap_or_default(),
            id: f.id,
            group: f.group,
            title: f.title,
            date: f.date,
            status: f.status,
            country: f.country,
            barcode: f.barcode,
            catalog_number: f.catalog_number,
            label: f.label,
            media: f.media,
            deezer: f.deezer,
            apple: f.apple,
        })
        .collect();
    Ok(ReleaseEditions { editions, more })
}
