//! The official videos of one artist, from the MusicBrainz mirror.
use super::{ApiError, PgPool, Uuid, saved};
use crate::musicbrainz::Mirror;
use heya_metadata_api::{ArtistVideos, MusicVideoCatalog, VideoEvidence, VideoWork};
use std::collections::{BTreeMap, HashMap};

/// Videos of one artist, or None without a saved artist record.
pub(in crate::http) async fn read(
    pool: &PgPool,
    id: Uuid,
) -> Result<Option<ArtistVideos>, ApiError> {
    let Some(center) = saved(pool, id).await?.filter(|c| c.kind == "artist") else {
        return Ok(None);
    };
    let mut videos = Vec::new();
    if let Some(artist) = center.mbid {
        let mirror = Mirror::published(pool)
            .await
            .map_err(ApiError::unavailable)?;
        if let Some(mirror) = mirror.filter(|m| m.has("recording")) {
            videos = mirror.videos(artist).await.map_err(ApiError::unavailable)?;
        }
    }
    Ok(Some(ArtistVideos {
        artist_id: id,
        videos,
    }))
}

#[derive(sqlx::FromRow)]
struct Row {
    provider: String,
    external_id: String,
    title: String,
    version: Option<String>,
    youtube: Option<String>,
    year: Option<i32>,
    director: Option<String>,
    channel: Option<String>,
    url: Option<String>,
    candidate: bool,
    song: Option<Uuid>,
    featured: bool,
}

/// One source may have multiple uploads for the same work. Only a shared
/// video ID can join providers. In particular a title never joins two cuts.
fn combine(mut works: Vec<VideoWork>, rows: Vec<Row>) -> Vec<VideoWork> {
    let mut additional: BTreeMap<_, VideoWork> = BTreeMap::new();
    for row in rows {
        let id = format!("{}:{}", row.provider, row.external_id);
        let work = additional.entry(id.clone()).or_insert_with(|| VideoWork {
            id,
            title: row.title,
            version: row.version,
            year: row.year,
            candidate: row.candidate,
            featured: row.featured,
            ..Default::default()
        });
        work.sources.push(VideoEvidence {
            provider: row.provider,
            external_id: row.external_id,
            url: row.url,
            youtube: row.youtube,
            director: row.director,
            channel: row.channel,
            song: row.song,
        });
    }
    let mut uploads = HashMap::<String, Option<usize>>::new();
    for (i, work) in works.iter().enumerate() {
        for id in work.sources.iter().filter_map(|s| s.youtube.clone()) {
            uploads
                .entry(id)
                .and_modify(|v| *v = None)
                .or_insert(Some(i));
        }
    }
    let mut extra: Vec<_> = additional.into_values().collect();
    extra.sort_by_key(|w| (w.candidate, !w.id.starts_with("imvdb:")));
    for mut work in extra {
        let mut matched = None;
        let mut conflict = false;
        for id in work.sources.iter().filter_map(|s| s.youtube.as_ref()) {
            match uploads.get(id) {
                Some(Some(i)) if matched.is_none_or(|old| old == *i) => matched = Some(*i),
                Some(_) => conflict = true,
                None => {}
            }
        }
        if conflict {
            work.candidate = true;
            works.push(work);
            continue;
        }
        let index = matched.unwrap_or(works.len());
        for id in work.sources.iter().filter_map(|s| s.youtube.clone()) {
            uploads.insert(id, Some(index));
        }
        if let Some(i) = matched {
            let known = &mut works[i];
            known.year = known.year.or(work.year);
            known.version = known.version.take().or(work.version);
            known.sources.extend(work.sources);
        } else {
            works.push(work);
        }
    }
    works.sort_by_cached_key(|v| {
        (
            v.candidate,
            v.featured,
            v.title.to_lowercase(),
            v.id.clone(),
        )
    });
    works
}

pub(in crate::http) async fn catalog(
    pool: &PgPool,
    id: Uuid,
    offset: usize,
    limit: usize,
) -> Result<Option<MusicVideoCatalog>, ApiError> {
    let Some(center) = saved(pool, id).await?.filter(|c| c.kind == "artist") else {
        return Ok(None);
    };
    let mut works = Vec::new();
    if let Some(artist) = center.mbid
        && let Some(mirror) = Mirror::published(pool)
            .await
            .map_err(ApiError::unavailable)?
        && mirror.has("recording")
    {
        works = mirror
            .video_works(artist)
            .await
            .map_err(ApiError::unavailable)?;
    }
    // A credit may list the artist twice. Collapse it before following
    // the songs, and look up a UUID only for a song with a provider row.
    // Materialize the short list once, independently of public provider count.
    let rows = sqlx::query_as::<_, Row>(
        "WITH artist AS (SELECT id FROM items WHERE uuid=$1 AND kind='artist'),
         credits AS (
           SELECT n.artist_credit_id,min(n.position)>0 AS featured FROM artist a
           JOIN artist_credit_names n ON n.artist_id=a.id GROUP BY n.artist_credit_id),
         targets AS MATERIALIZED (
           SELECT r.source_id,r.provider,r.read_at,NULL::uuid AS song,false AS featured FROM artist a
           JOIN source_records r ON r.item_id=a.id AND r.provider IN ('imvdb','youtube')
           UNION ALL
           SELECT r.source_id,r.provider,r.read_at,i.uuid,c.featured FROM credits c
           JOIN songs s ON s.artist_credit_id=c.artist_credit_id
           JOIN source_records r ON r.item_id=s.item_id AND r.provider='audiodb'
           JOIN items i ON i.id=s.item_id JOIN musicbrainz_records m ON m.item_id=i.id)
         SELECT t.provider,v.external_id,v.title,nullif(v.youtube,'') AS youtube,v.year,
             v.director,v.channel,v.url,v.candidate,t.song,v.version,(t.featured OR v.featured) AS featured
         FROM targets t
         JOIN source_rules k ON k.provider=t.provider AND k.public
         JOIN source_music_videos v ON v.source_id=t.source_id
         WHERE (k.keep_days IS NULL OR t.read_at>now()-make_interval(days=>k.keep_days))
         ORDER BY t.provider,v.external_id,v.youtube",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let pending = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM sources s JOIN source_rules r USING(provider)
          WHERE r.public AND s.state IN ('waiting','running') AND
          (s.key=$1::uuid::text AND ((s.provider='imvdb' AND s.section='artist')
                                   OR (s.provider='youtube' AND s.section='artist_videos'))
           OR s.provider='audiodb' AND s.section='song' AND s.key IN (
               SELECT i.uuid::text FROM items a JOIN artist_credit_names n ON n.artist_id=a.id
               JOIN songs o ON o.artist_credit_id=n.artist_credit_id JOIN items i ON i.id=o.item_id
               WHERE a.uuid=$1 AND a.kind='artist')))",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let works = combine(works, rows);
    let confirmed = works.partition_point(|v| !v.candidate);
    let total = works.len();
    let end = offset.saturating_add(limit);
    Ok(Some(MusicVideoCatalog {
        artist_id: id,
        confirmed,
        candidates: total - confirmed,
        pending,
        videos: works.into_iter().skip(offset).take(limit).collect(),
        next: (end < total).then_some(end),
    }))
}
