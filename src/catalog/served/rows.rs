//! Write the small row of each edition, which orders and filters lists. A batch
//! of any size takes the same number of statements. JSON here is only the form of
//! a statement's parameter.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Value, json};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use super::{kind, names, read::SOURCES, relation_date, row};
use crate::catalog::{
    compose::Composed,
    model::{Detail, Image, Rating},
};

const COVERS: [&str; 9] = [
    "poster",
    "movieposter",
    "tvposter",
    "still",
    "front",
    "cover",
    "profile",
    "artistthumb",
    "entry_poster",
];
const BACKDROPS: [&str; 7] = [
    "backdrop",
    "artistbackground",
    "artist4kbackground",
    "moviebackground",
    "movie4kbackground",
    "showbackground",
    "show4kbackground",
];

/// The images a tile, a heading or a spotlight can choose from, each bounded
/// by itself so that a long list of one cannot displace the others.
pub(super) fn choose_art(images: &[Image]) -> Vec<&Image> {
    let english = |a: &Image| match a.language.as_deref() {
        Some("en" | "en-US") => 0,
        None => 1,
        _ => 2,
    };
    let likes = |a: &Image| std::cmp::Reverse(a.likes.unwrap_or(0));
    let width = |a: &Image| std::cmp::Reverse(a.width);
    let mut covers: Vec<_> = images
        .iter()
        .filter(|a| COVERS.contains(&a.category.as_str()))
        .collect();
    covers.sort_by_key(|a| {
        let source = match a.source.as_str() {
            "deezer" => 0,
            "tidal" => 1,
            "tmdb" => 2,
            "discogs" => 4,
            _ => 3,
        };
        (english(a), likes(a), source, width(a), &a.id)
    });
    covers.truncate(8);
    let mut backdrops: Vec<_> = images
        .iter()
        .filter(|a| a.language.is_none() && BACKDROPS.contains(&a.category.as_str()))
        .collect();
    backdrops.sort_by_key(|a| (a.source != "tmdb", likes(a), width(a), &a.id));
    backdrops.truncate(8);
    let mut logos: Vec<_> = images
        .iter()
        .filter(|a| {
            (a.category.ends_with("logo") || a.path.contains("/clearlogo"))
                && matches!(
                    a.language.as_deref().unwrap_or_default(),
                    "en" | "en-US" | "" | "und" | "00" | "xx"
                )
        })
        .collect();
    logos.sort_by_key(|a| {
        (
            english(a) != 0,
            likes(a),
            !a.category.starts_with("hd"),
            width(a),
            &a.id,
        )
    });
    logos.truncate(24);
    covers.extend(backdrops);
    covers.extend(logos);
    covers
}

fn score(ratings: &[Rating]) -> Option<&Rating> {
    ratings
        .iter()
        .find(|r| r.system == "Internet Movie Database")
        .or_else(|| ratings.iter().find(|r| r.system == "TMDB"))
        .or_else(|| ratings.first())
}

/// The columns of the row of an edition.
fn columns(item: &Composed, providers: &[String]) -> Result<Value> {
    let record = &item.record;
    let kind = kind(record)?;
    let mbid = record
        .ids
        .get("musicbrainz")
        .and_then(|v| Uuid::parse_str(v).ok());
    let mut keys = vec![record.id.to_string()];
    keys.extend(record.ids.values().map(|v| v.to_lowercase()));
    let mut providers: BTreeSet<&str> = providers.iter().map(String::as_str).collect();
    if mbid.is_some()
        && matches!(
            kind.as_str(),
            "artist" | "release_group" | "release" | "recording" | "work"
        )
    {
        providers.insert("musicbrainz");
    }
    let mut seen = BTreeSet::new();
    let genre_keys: Vec<String> = record
        .genres
        .iter()
        .map(|g| g.trim().to_lowercase())
        .filter(|g| !g.is_empty() && seen.insert(g.clone()))
        .collect();
    let rating = score(&record.ratings);
    Ok(json!({
        "entity_id": record.id,
        "language": record.language,
        "names": names(item)?,
        "digest": hex::encode(row(item, 0, Vec::new())?.digest()),
        "kind": kind,
        "title": record.title,
        "date": record.date.as_deref().unwrap_or_default(),
        "latest_release": relation_date(&item.links),
        "mbid": mbid,
        "keys": keys,
        "providers": providers,
        "genre_keys": genre_keys,
        "votes": record.ratings.iter().filter_map(|r| r.votes).max().unwrap_or(0),
        "has_cover": record.artwork.iter().any(|a| COVERS.contains(&a.category.as_str())),
        "summary": crate::http::browse::summary(&record.detail),
        "popularity": match &record.detail { Detail::Movie(m) => m.popularity, _ => None },
        "rating_source": rating.map(|r| &r.source),
        "rating_system": rating.map(|r| &r.system),
        "rating_value": rating.map(|r| r.value),
        "rating_scale": rating.map(|r| r.scale),
    }))
}

const UPSERT: &str = "
INSERT INTO projection AS p(entity_id,language,revision,names,catalog_digest,kind,title,date,
    latest_release,body,links,mbid,keys,providers,genre_keys,votes,has_cover,summary,
    popularity,rating_source,rating_system,rating_value,rating_scale)
SELECT r.entity_id,r.language,1,r.names,decode(r.digest,'hex'),r.kind,r.title,r.date,
    r.latest_release,NULL::jsonb,NULL::jsonb,r.mbid,r.keys,r.providers,r.genre_keys,r.votes,r.has_cover,
    r.summary,r.popularity,r.rating_source,r.rating_system,r.rating_value,r.rating_scale
FROM jsonb_to_recordset($1) AS r(entity_id uuid,language text,names text[],digest text,kind text,
    title text,date text,latest_release text,mbid uuid,keys text[],providers text[],
    genre_keys text[],votes bigint,has_cover boolean,summary text,popularity float8,
    rating_source text,rating_system text,rating_value float8,rating_scale float8)
ORDER BY r.entity_id,r.language
ON CONFLICT(entity_id,language) DO UPDATE SET
    revision=p.revision+(p.catalog_digest IS DISTINCT FROM excluded.catalog_digest OR NOT p.visible)::int
        *$2::int,
    names=excluded.names,catalog_digest=excluded.catalog_digest,kind=excluded.kind,
    title=excluded.title,date=excluded.date,latest_release=excluded.latest_release,body=NULL,
    links=NULL,localized='{}',visible=true,mbid=excluded.mbid,keys=excluded.keys,
    providers=excluded.providers,genre_keys=excluded.genre_keys,
    overview_source=NULL,overview_language=NULL,
    votes=excluded.votes,has_cover=excluded.has_cover,summary=excluded.summary,
    popularity=excluded.popularity,
    rating_source=excluded.rating_source,rating_system=excluded.rating_system,
    rating_value=excluded.rating_value,rating_scale=excluded.rating_scale
WHERE $3 OR p.catalog_digest IS DISTINCT FROM excluded.catalog_digest OR NOT p.visible
RETURNING entity_id,language,revision";

/// Write the rows of these editions. An edition whose digest changed, or that
/// was hidden, gets the next revision and is returned. With `force`, every
/// row is rewritten and returned, and no revision changes.
pub(crate) async fn store(
    conn: &mut PgConnection,
    items: &[Composed],
    force: bool,
) -> Result<Vec<(Uuid, String, i64)>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = items
        .iter()
        .map(|i| i.record.id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut providers: BTreeMap<Uuid, Vec<String>> = BTreeMap::new();
    let found: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,provider FROM source_record
         WHERE entity_id=ANY($1) AND document IS NOT NULL
         UNION SELECT entity_id,provider FROM imported_source WHERE entity_id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (id, provider) in found {
        providers.entry(id).or_default().push(provider);
    }
    let rows = items
        .iter()
        .map(|item| {
            columns(
                item,
                providers.get(&item.record.id).map_or(&[], Vec::as_slice),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let changed: Vec<(Uuid, String, i64)> = sqlx::query_as(UPSERT)
        .bind(Json(rows))
        .bind(i32::from(!force))
        .bind(force)
        .fetch_all(&mut *conn)
        .await?;
    credit(conn).await?;
    if changed.is_empty() {
        return Ok(changed);
    }
    choose_main(conn, &ids).await?;
    point_overviews(conn, items, &changed).await?;
    Ok(changed)
}

/// Point each written edition at the `description` row that holds its text.
async fn point_overviews(
    conn: &mut PgConnection,
    items: &[Composed],
    changed: &[(Uuid, String, i64)],
) -> Result<()> {
    let written: BTreeSet<(Uuid, &str)> = changed.iter().map(|c| (c.0, c.1.as_str())).collect();
    let texts: Vec<Value> = items
        .iter()
        .filter(|i| written.contains(&(i.record.id, i.record.language.as_str())))
        .filter_map(|i| {
            let overview = i.record.overview.as_ref()?;
            Some(json!({
                "entity_id": i.record.id, "language": i.record.language, "overview": overview,
            }))
        })
        .collect();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE projection p SET overview_source=f.source,overview_language=f.tag
         FROM (SELECT DISTINCT ON (r.entity_id,r.language) r.entity_id,r.language,d.source,
                   d.language AS tag
               FROM jsonb_to_recordset($1) AS r(entity_id uuid,language text,overview text)
               JOIN {SOURCES} s ON s.entity_id=r.entity_id
               JOIN description d ON d.source=s.source_key AND d.body=r.overview
               ORDER BY r.entity_id,r.language,d.source,d.language) f
         WHERE p.entity_id=f.entity_id AND p.language=f.language"
    )))
    .bind(Json(texts))
    .execute(conn)
    .await?;
    Ok(())
}

/// Mark the edition of each record that browsing shows, and return them.
pub(super) async fn choose_main(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<BTreeSet<(Uuid, String)>> {
    sqlx::query(
        "UPDATE projection p SET main=(p.language IS NOT DISTINCT FROM m.language AND p.visible)
         FROM (SELECT DISTINCT ON (entity_id) entity_id,language FROM projection
               WHERE entity_id=ANY($1)
               ORDER BY entity_id,visible DESC,(language='en-US') DESC,(language='und') DESC,language) m
         WHERE p.entity_id=m.entity_id AND p.entity_id=ANY($1)
           AND p.main IS DISTINCT FROM (p.language=m.language AND p.visible)",
    )
    .bind(ids)
    .execute(&mut *conn)
    .await?;
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,language FROM projection WHERE entity_id=ANY($1) AND main",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Count again some of the titles that credit people and collections whose
/// credits have changed. Returns how many it took.
pub(super) async fn credit(conn: &mut PgConnection) -> Result<usize> {
    let mut references: Vec<i32> = sqlx::query_scalar(
        "DELETE FROM credit_dirty WHERE ctid IN
             (SELECT ctid FROM credit_dirty LIMIT 2000 FOR UPDATE SKIP LOCKED)
         RETURNING reference",
    )
    .fetch_all(&mut *conn)
    .await?;
    let taken = references.len();
    if taken == 0 {
        return Ok(0);
    }
    references.sort_unstable();
    references.dedup();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "WITH used AS (
            SELECT person AS reference,source,true AS acting FROM cast_credit WHERE person=ANY($1)
            UNION ALL SELECT person,source,false FROM crew_credit WHERE person=ANY($1)
            UNION ALL SELECT collection,source,true FROM collection WHERE collection=ANY($1)
         ), a AS (
            SELECT u.reference,count(DISTINCT s.entity_id)::int AS titles,bool_or(u.acting) AS acting
            FROM used u JOIN {SOURCES} s ON s.source_key=u.source GROUP BY u.reference
         ), gone AS (
            DELETE FROM credited c WHERE c.reference=ANY($1)
              AND NOT EXISTS (SELECT FROM a WHERE a.reference=c.reference)
         )
         INSERT INTO credited AS c(reference,titles,acting)
         SELECT reference,titles,acting FROM a ORDER BY reference
         ON CONFLICT(reference) DO UPDATE SET titles=excluded.titles,acting=excluded.acting
         WHERE (c.titles,c.acting) IS DISTINCT FROM (excluded.titles,excluded.acting)"
    )))
    .bind(&references)
    .execute(conn)
    .await?;
    Ok(taken)
}
