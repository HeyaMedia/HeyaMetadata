//! The editions of an album with their songs, for a media server that looks
//! for the one its files are. Reading is of stored data only: nothing is
//! queued, looked up or fetched. Only an asked search goes to a store.
use super::{flows, store_search};
use crate::{
    movies::{self, Admission},
    sources,
};
use anyhow::Result;
use heya_metadata_api::{
    BarcodeRelease, BarcodeReleases, EDITIONS, EditionSong, EditionsAnswer, EditionsAsk,
    EditionsSearchState, RecordingVersion, RecordingVersions, ReleaseEdition, ReleaseEditions,
};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

/// The editions of each asked release or release group: the release itself,
/// the releases of its group, and releases of the same artist with the same
/// title. When there are too many, those with a song count closest to the
/// caller's are kept. None for any other ID.
const EDITIONS_SQL: &str = "
WITH asked AS (
    SELECT * FROM unnest($1::uuid[], $2::int8[]) WITH ORDINALITY AS a(id, wanted, ask)
),
bound AS MATERIALIZED (
    SELECT a.ask, a.wanted, i.id, i.title, i.kind::text AS kind, r.album_id, n.artist_id
    FROM asked a
    JOIN items i ON i.uuid=a.id
    LEFT JOIN releases r ON r.item_id=i.id
    LEFT JOIN albums g ON g.item_id=i.id
    LEFT JOIN artist_credit_names n
        ON n.artist_credit_id=coalesce(r.artist_credit_id, g.artist_credit_id) AND n.position=0
    WHERE i.kind IN ('release','album')
),
found AS (
    SELECT ask, wanted, id FROM bound WHERE kind='release'
    UNION
    SELECT b.ask, b.wanted, r.item_id FROM bound b
    JOIN releases r ON r.album_id=coalesce(b.album_id, CASE b.kind WHEN 'album' THEN b.id END)
    UNION
    SELECT b.ask, b.wanted, i.id FROM bound b
    JOIN items i ON i.kind='release' AND fold(i.title)=fold(b.title)
    JOIN releases r ON r.item_id=i.id
    JOIN artist_credit_names n ON n.artist_credit_id=r.artist_credit_id AND n.position=0
        AND n.artist_id=b.artist_id
),
counted AS (
    SELECT f.ask, f.wanted, f.id,
        greatest((SELECT count(*) FROM tracks t WHERE t.release_id=f.id),
                 (SELECT count(*) FROM relations l
                  WHERE l.item_id=f.id AND l.type='store_track')) AS songs
    FROM found f
),
ranked AS (
    SELECT c.ask, c.id AS item_id, i.uuid AS id, i.title, i.date,
        row_number() OVER (PARTITION BY c.ask
            ORDER BY abs(c.songs-c.wanted), i.date NULLS LAST, i.uuid) AS place,
        count(*) OVER (PARTITION BY c.ask) AS total
    FROM counted c
    JOIN items i ON i.id=c.id
    WHERE c.songs>0
)
SELECT k.ask, k.item_id, k.id, g.uuid AS \"group\", k.title, k.date,
       status.name AS status, country.code AS country, r.barcode,
       label.catalog_number, label.title AS label,
       (SELECT t.name FROM discs d JOIN terms t ON t.id=d.format_id
        WHERE d.release_id=k.item_id ORDER BY d.position LIMIT 1) AS media,
       (SELECT min(x.value) FROM external_ids x
        WHERE x.item_id=k.item_id AND x.provider='deezer') AS deezer,
       (SELECT min(x.value) FROM external_ids x
        WHERE x.item_id=k.item_id AND x.provider='apple') AS apple,
       k.total
FROM ranked k
JOIN releases r ON r.item_id=k.item_id
LEFT JOIN items g ON g.id=r.album_id
LEFT JOIN terms status ON status.id=r.status_id
LEFT JOIN terms country ON country.id=r.country_id
LEFT JOIN LATERAL (
    SELECT l.catalog_number, n.title FROM release_labels l
    JOIN items n ON n.id=l.label_id WHERE l.release_id=k.item_id
    ORDER BY l.position LIMIT 1
) label ON true
WHERE k.place<=$3
ORDER BY k.ask, k.place";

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
    ask: i64,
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
    Ok(read_many(pool, &[(id, songs)]).await?.remove(0))
}

/// The editions of several albums with the same two queries, in the order asked.
pub(crate) async fn read_many(
    pool: &PgPool,
    asked: &[(Uuid, i64)],
) -> Result<Vec<ReleaseEditions>> {
    let found: Vec<Found> = sqlx::query_as(EDITIONS_SQL)
        .bind(asked.iter().map(|(id, _)| *id).collect::<Vec<_>>())
        .bind(
            asked
                .iter()
                .map(|(_, songs)| (*songs).clamp(0, 10_000))
                .collect::<Vec<_>>(),
        )
        .bind(EDITIONS as i64)
        .fetch_all(pool)
        .await?;
    let mut ids: Vec<i32> = found.iter().map(|f| f.item_id).collect();
    ids.sort_unstable();
    ids.dedup();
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
    let mut answers: Vec<ReleaseEditions> = asked
        .iter()
        .map(|_| ReleaseEditions {
            editions: Vec::new(),
            more: false,
        })
        .collect();
    for f in found {
        let Some(answer) = answers.get_mut((f.ask - 1).max(0) as usize) else {
            continue;
        };
        answer.more = f.total > EDITIONS as i64;
        answer.editions.push(ReleaseEdition {
            songs: listed.get(&f.item_id).cloned().unwrap_or_default(),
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
        });
    }
    Ok(answers)
}

/// Songs in one answer before the rest has to be asked for again.
const ANSWER_SONGS: usize = 20_000;

/// The answers of an exchange. An album that the caller already has costs only
/// its hash, and the first album is always answered.
pub(crate) async fn exchange(pool: &PgPool, asked: &[EditionsAsk]) -> Result<Vec<EditionsAnswer>> {
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<(Uuid, i64)> = asked.iter().map(|a| (a.id, i64::from(a.songs))).collect();
    let mut songs = 0;
    read_many(pool, &ids)
        .await?
        .into_iter()
        .zip(asked)
        .map(|(found, ask)| {
            let hash = hex::encode(Sha256::digest(serde_json::to_vec(&found)?));
            let unchanged = ask.hash.as_deref() == Some(hash.as_str());
            let size: usize = found.editions.iter().map(|e| e.songs.len()).sum();
            if !unchanged && songs > 0 && songs + size > ANSWER_SONGS {
                songs = ANSWER_SONGS;
                return Ok(EditionsAnswer {
                    status: 413,
                    ..Default::default()
                });
            }
            if !unchanged {
                songs += size;
            }
            Ok(EditionsAnswer {
                status: 200,
                hash: Some(hash),
                unchanged,
                editions: if unchanged {
                    Vec::new()
                } else {
                    found.editions
                },
                more: found.more,
            })
        })
        .collect()
}

/// Records of one search that are read.
const SEARCH_READS: usize = 3;

/// One Deezer album search with the title and first artist of the record, and
/// a read of the albums that it names. Both go through the normal queue, and a
/// saved answer is not asked again. Deezer's songs appear among the editions.
///
/// `may` counts one request that the store has yet to answer. When it says no,
/// the caller has to come back later.
pub(crate) async fn search(
    pool: &PgPool,
    id: Uuid,
    may: impl Fn() -> bool,
) -> Result<EditionsSearchState> {
    let named: Option<(String, String)> = sqlx::query_as(
        "SELECT i.title, artist.title FROM items i
         LEFT JOIN releases r ON r.item_id=i.id
         LEFT JOIN albums g ON g.item_id=i.id
         JOIN artist_credit_names n
             ON n.artist_credit_id=coalesce(r.artist_credit_id, g.artist_credit_id) AND n.position=0
         JOIN items artist ON artist.id=n.artist_id
         WHERE i.uuid=$1 AND i.kind IN ('release','album')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((title, artist)) = named else {
        return Ok(EditionsSearchState::Done);
    };
    let key = store_search::edition_search(&title, &artist)?;
    match seek(pool, &key, &may).await? {
        Admission::Pending(_) => return Ok(EditionsSearchState::Pending),
        Admission::Paused | Admission::Full => return Ok(EditionsSearchState::Unavailable),
        Admission::Fresh => {}
        _ => return Ok(EditionsSearchState::Done),
    }
    let choices = {
        let mut conn = pool.acquire().await?;
        match sources::status(&mut conn, &key).await? {
            Some(source) => flows::answered_choices(&mut conn, source.id, &key).await?,
            None => Vec::new(),
        }
    };
    let mut state = EditionsSearchState::Done;
    let found = choices.iter().filter_map(|c| c.ids.get("deezer"));
    for id in found.take(SEARCH_READS) {
        let record = store_search::album_record(id);
        match seek(pool, &record, &may).await? {
            Admission::Pending(_) => state = EditionsSearchState::Pending,
            Admission::Paused | Admission::Full => return Ok(EditionsSearchState::Unavailable),
            _ => {}
        }
    }
    Ok(state)
}

/// Ask a store once. These requests get no receipt, so the queue limit of a
/// caller does not see them.
async fn seek(
    pool: &PgPool,
    key: &crate::movies::SourceKey,
    may: &impl Fn() -> bool,
) -> Result<Admission> {
    let known = sources::status(&mut *pool.acquire().await?, key).await?;
    let asks = known.is_none_or(|s| match s.state.as_str() {
        "waiting" | "running" => false,
        "ready" | "missing" => !s.fresh,
        _ => s.stale,
    });
    if asks && !may() {
        return Ok(Admission::Full);
    }
    movies::admit(pool, crate::movies::Ticket::Internal, key, None, false).await
}

/// The MusicBrainz releases with a barcode, from saved data. One code is
/// written with and without its leading zeros.
pub(crate) async fn barcode(pool: &PgPool, code: &str) -> Result<BarcodeReleases> {
    let short = code.trim_start_matches('0');
    let mut codes = vec![code.to_owned(), short.to_owned()];
    codes.extend([12, 13, 14].map(|width| format!("{short:0>width$}")));
    let rows: Vec<(Uuid, Option<Uuid>, String, Vec<String>)> = sqlx::query_as(
        "SELECT i.uuid,g.uuid,i.title,
            array(SELECT n.name FROM artist_credit_names n
                  WHERE n.artist_credit_id=r.artist_credit_id ORDER BY n.position)
         FROM releases r JOIN items i ON i.id=r.item_id
         LEFT JOIN items g ON g.id=r.album_id
         WHERE r.barcode=ANY($1)
           AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
         ORDER BY i.uuid LIMIT 25",
    )
    .bind(codes)
    .fetch_all(pool)
    .await?;
    Ok(BarcodeReleases {
        releases: rows
            .into_iter()
            .map(|(id, group, title, artists)| BarcodeRelease {
                id,
                group,
                title,
                artists,
            })
            .collect(),
    })
}

/// Other recordings of a recording's artists with one of two titles, from saved
/// data, with the albums that hold each.
pub(crate) async fn versions(
    pool: &PgPool,
    id: Uuid,
    title: &str,
    also: &str,
) -> Result<RecordingVersions> {
    let rows: Vec<(Uuid, String, Option<String>, Option<i64>, Vec<String>)> = sqlx::query_as(
        "WITH here AS (
            SELECT s.item_id,n.artist_id FROM items i JOIN songs s ON s.item_id=i.id
            JOIN artist_credit_names n ON n.artist_credit_id=s.artist_credit_id
            WHERE i.uuid=$1
         )
         SELECT i.uuid,i.title,i.disambiguation,s.length_ms::bigint,
            array(SELECT DISTINCT g.title FROM tracks t JOIN releases r ON r.item_id=t.release_id
                  JOIN items g ON g.id=r.album_id WHERE t.song_id=i.id LIMIT 50)
         FROM items i JOIN songs s ON s.item_id=i.id
         WHERE i.kind='song' AND (fold(i.title)=fold($2) OR fold(i.title)=fold($3))
           AND i.id NOT IN (SELECT item_id FROM here)
           AND EXISTS (SELECT 1 FROM artist_credit_names n
               WHERE n.artist_credit_id=s.artist_credit_id
                 AND n.artist_id IN (SELECT artist_id FROM here))
         ORDER BY i.uuid LIMIT 100",
    )
    .bind(id)
    .bind(title)
    .bind(also)
    .fetch_all(pool)
    .await?;
    Ok(RecordingVersions {
        recordings: rows
            .into_iter()
            .map(
                |(id, title, disambiguation, length_ms, albums)| RecordingVersion {
                    id,
                    title,
                    disambiguation,
                    length_ms,
                    albums,
                },
            )
            .collect(),
    })
}
