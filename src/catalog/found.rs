//! Search the providers when our own records have no match, and keep what they
//! return as light records. A later search finds those, whatever its wording.
//! Their full data is fetched only when somebody opens or selects one.
use super::{
    Tx,
    candidates::{Choice, Query},
    lookup::{self, Decision, Hit, name_key},
    model::Claims,
};
use crate::movies::{self, Admission, SourceKey};
use anyhow::Result;
use riverqueue::Client;
use sqlx::{PgPool, types::Json};
use std::time::Duration;
use uuid::Uuid;

/// A light record keeps one identity. The full record brings the others.
const SCHEMES: [&str; 4] = ["tmdb", "musicbrainz", "deezer", "apple"];
/// Kinds to ask for when a search names none.
pub const GENERAL: [&str; 5] = ["movie", "tv", "person", "artist", "release_group"];

fn identity(ids: &Claims) -> Option<(&str, &str)> {
    SCHEMES
        .iter()
        .find_map(|scheme| Some((*scheme, ids.get(*scheme)?.as_str())))
}

/// The source that searches a kind by title. Books have none.
pub(super) fn key(kind: &str, query: &Query, lang: &str) -> Result<Option<SourceKey>> {
    let provider = match kind {
        "movie" | "tv" | "person" | "anime" => "tmdb",
        kind if super::music::endpoint(kind).is_some() => "musicbrainz",
        _ => return Ok(None),
    };
    Ok(Some(SourceKey::new(
        provider,
        &format!("search_{kind}"),
        &serde_json::to_string(query)?,
        lang,
    )))
}

/// Keep search results and give each one a catalog identity. Fingerprint
/// results are private evidence and never enter this list.
pub(super) async fn save(tx: &mut Tx<'_>, choices: &[Choice]) -> Result<Vec<Option<Uuid>>> {
    let rows: Vec<_> = choices
        .iter()
        .enumerate()
        .filter(|(_, c)| c.recording.is_none())
        .filter_map(|(position, c)| {
            let (scheme, value) = identity(&c.ids)?;
            let title = c.store.as_ref().map_or(&c.title, |s| &s.title);
            Some(serde_json::json!({
                "position": position, "kind": c.kind, "scheme": scheme, "value": value,
                "title": title, "artist": c.artist, "date": c.date,
                "duration_ms": c.duration_ms, "name": name_key(title),
            }))
        })
        .collect();
    let mut ids = vec![None; choices.len()];
    if rows.is_empty() {
        return Ok(ids);
    }
    // Two searches can return the same new record at once.
    let shared = choices
        .iter()
        .filter(|c| c.recording.is_none())
        .all(|c| super::music::mergeable(&c.kind));
    let keys: Vec<String> = choices
        .iter()
        .filter(|c| c.recording.is_none())
        .filter_map(|c| {
            let (scheme, value) = identity(&c.ids)?;
            Some(super::store::claim_key(&c.kind, scheme, value))
        })
        .collect();
    if !(shared && super::store::lock_claims(tx, &keys).await?) {
        super::store::lock(tx).await?;
    }
    let saved: Vec<(i32, Uuid)> = sqlx::query_as(
        "WITH requested AS MATERIALIZED (
           SELECT DISTINCT ON (kind,scheme,value) r.*,gen_random_uuid() AS proposed
           FROM jsonb_to_recordset($1) AS r(position int,kind text,scheme text,value text,
             title text,artist text,date text,duration_ms bigint,name text)
           ORDER BY kind,scheme,value,position
         ), missing AS MATERIALIZED (
           SELECT r.* FROM requested r WHERE NOT EXISTS (SELECT FROM claim c
             WHERE (c.kind,c.scheme,c.value)=(r.kind,r.scheme,r.value))
         ), entities AS (
           INSERT INTO entity(id,kind) SELECT proposed,kind FROM missing RETURNING id
         ), added AS (
           INSERT INTO claim(kind,scheme,value,entity_id) SELECT kind,scheme,value,id FROM missing
             JOIN entities ON id=proposed RETURNING kind,scheme,value,entity_id
         ), kept AS (
           INSERT INTO found(kind,scheme,value,title,artist,date,duration_ms,name)
           SELECT kind,scheme,value,title,artist,date,duration_ms,name FROM requested
           ON CONFLICT (kind,scheme,value) DO UPDATE SET title=excluded.title,name=excluded.name,
             artist=coalesce(excluded.artist,found.artist),date=coalesce(excluded.date,found.date),
             duration_ms=coalesce(excluded.duration_ms,found.duration_ms),seen=now()
         )
         SELECT r.position,a.entity_id FROM requested r JOIN added a USING(kind,scheme,value)
         UNION ALL
         SELECT r.position,c.entity_id FROM requested r JOIN claim c USING(kind,scheme,value)
         JOIN entity e ON e.id=c.entity_id AND NOT e.retired",
    )
    .bind(Json(rows))
    .fetch_all(&mut **tx)
    .await?;
    for (position, id) in saved {
        ids[position as usize] = Some(id);
    }
    Ok(ids)
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    kind: String,
    scheme: String,
    value: String,
    title: String,
    artist: Option<String>,
    date: Option<String>,
    duration_ms: Option<i64>,
    exact: bool,
}

/// Add light records that have no full one yet. Exact titles come first.
pub async fn extend(
    pool: &PgPool,
    hits: &mut Vec<Hit>,
    query: &str,
    kind: Option<&str>,
    year: Option<i32>,
    limit: i64,
) -> Result<()> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id,f.kind,f.scheme,f.value,f.title,f.artist,f.date,f.duration_ms,f.name=$1 AS exact
         FROM found f JOIN claim c USING(kind,scheme,value)
         JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
         WHERE (f.name=$1 OR f.words @@ plainto_tsquery('simple',$2))
           AND ($3::text IS NULL OR f.kind=$3) AND ($4::text IS NULL OR left(f.date,4)=$4)
           AND NOT EXISTS (SELECT FROM projection p WHERE p.entity_id=e.id)
         ORDER BY exact DESC,f.seen DESC,f.scheme,f.value LIMIT $5",
    )
    .bind(name_key(query))
    .bind(query)
    .bind(kind)
    .bind(year.map(|y| y.to_string()))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let musicbrainz: Option<Uuid> = (r.scheme == "musicbrainz")
            .then(|| r.value.parse().ok())
            .flatten();
        let known = hits.iter_mut().find(|h| {
            h.id == Some(r.id)
                || (h.kind == r.kind && musicbrainz.is_some() && h.musicbrainz == musicbrainz)
        });
        if let Some(hit) = known {
            // The mirror knows the title. We know who made it and its identity.
            hit.id = hit.id.or(Some(r.id));
            hit.artist = hit.artist.take().or(r.artist);
            hit.duration_ms = hit.duration_ms.or(r.duration_ms);
            continue;
        }
        hits.push(Hit {
            id: Some(r.id),
            musicbrainz,
            kind: r.kind,
            title: r.title,
            artist: r.artist,
            date: r.date,
            duration_ms: r.duration_ms,
            exact: r.exact,
            ..Default::default()
        });
    }
    hits.sort_by_key(|hit| !hit.exact);
    hits.truncate(limit as usize);
    Ok(())
}

/// The kind, IDs and source that turn a light record into a full one.
pub(super) async fn detail<'a>(
    db: impl sqlx::PgExecutor<'a>,
    id: Uuid,
    lang: &str,
) -> Result<Option<(String, Claims, SourceKey)>> {
    let row: Option<(String, Json<Claims>)> = sqlx::query_as(
        "SELECT e.kind,jsonb_object_agg(c.scheme,c.value) FROM entity e JOIN claim c ON c.entity_id=e.id
         WHERE e.id=$1 AND NOT e.retired AND e.redirect IS NULL
           AND NOT EXISTS (SELECT FROM projection p WHERE p.entity_id=e.id)
           AND EXISTS (SELECT FROM claim x JOIN found f USING(kind,scheme,value) WHERE x.entity_id=e.id)
         GROUP BY e.kind",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|(kind, Json(ids))| {
        let key = lookup::primary(&kind, &ids, lang)?;
        Some((kind, ids, key))
    }))
}

/// Fetch the full record of a light one. None if the ID is not a light record.
pub async fn request(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    id: Uuid,
    lang: &str,
) -> Result<Option<Decision>> {
    let Some((_, _, key)) = detail(pool, id, lang).await? else {
        return Ok(None);
    };
    lookup::request(pool, jobs, actor, &key, Some(id), false)
        .await
        .map(Some)
}

pub struct Ask<'a> {
    pub query: &'a str,
    pub kinds: &'a [&'a str],
    pub year: Option<i32>,
    pub language: &'a str,
}

/// How far the providers got.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Complete,
    /// The worker finishes the search. A later search finds its results.
    Running,
    /// A provider refused, failed or is paused. This is not an empty answer.
    Unavailable,
}

/// Ask the providers and wait a moment for their answers.
pub async fn outside(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    ask: &Ask<'_>,
    wait: Duration,
) -> Result<Progress> {
    let mut waiting = Vec::new();
    let mut progress = Progress::Complete;
    for kind in ask.kinds {
        let query = Query::text(ask.query, ask.year, None);
        let Some(key) = key(kind, &query, ask.language)? else {
            continue;
        };
        match movies::admit(pool, jobs, actor, &key, None, false, None).await? {
            Admission::Pending(_) | Admission::Fresh => waiting.push(key),
            Admission::Missing => {}
            _ => progress = Progress::Unavailable,
        }
    }
    let started = tokio::time::Instant::now();
    loop {
        let mut left = Vec::new();
        for key in waiting {
            match keep(pool, &key).await? {
                Progress::Running => left.push(key),
                Progress::Unavailable => progress = Progress::Unavailable,
                Progress::Complete => {}
            }
        }
        if left.is_empty() {
            return Ok(progress);
        }
        if started.elapsed() >= wait {
            return Ok(Progress::Running);
        }
        waiting = left;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Save the results of a finished search.
async fn keep(pool: &PgPool, key: &SourceKey) -> Result<Progress> {
    let row: Option<(String, Option<Json<Vec<Choice>>>)> = sqlx::query_as(
        "SELECT state,CASE WHEN state='ready' THEN document END FROM source_record
         WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
    )
    .bind(&key.provider)
    .bind(&key.kind)
    .bind(&key.external)
    .bind(&key.language)
    .fetch_optional(pool)
    .await?;
    let Some((state, choices)) = row else {
        return Ok(Progress::Unavailable);
    };
    if let Some(Json(choices)) = choices {
        let mut tx = pool.begin().await?;
        save(&mut tx, &choices).await?;
        tx.commit().await?;
    }
    Ok(match state.as_str() {
        "queued" | "running" => Progress::Running,
        "failed" => Progress::Unavailable,
        _ => Progress::Complete,
    })
}
