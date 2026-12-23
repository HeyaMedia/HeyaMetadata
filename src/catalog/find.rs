//! Search and lists over `items` and `titles`.

use anyhow::Result;
use sqlx::{AssertSqlSafe, PgPool};

use crate::items;

/// Matches of each way of searching that are ranked.
const POOL: i64 = 500;

/// The kind as a literal, so that the partial indexes can be used. It comes
/// from this list and never from the request.
fn literal(kind: &str) -> Option<&'static str> {
    Some(match items::kind(kind) {
        "movie" => "movie",
        "show" => "show",
        "season" => "season",
        "episode" => "episode",
        "person" => "person",
        "company" => "company",
        "collection" => "collection",
        "book" => "book",
        "artist" => "artist",
        "album" => "album",
        "release" => "release",
        "song" => "song",
        "work" => "work",
        "label" => "label",
        _ => return None,
    })
}

/// The table that has a row for every item of a kind, so that another kind can
/// be told apart without reading the item.
fn rows(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "movie" => "movies",
        "show" => "shows",
        "person" => "people",
        "company" => "companies",
        "artist" => "artists",
        "album" => "albums",
        "release" => "releases",
        "song" => "songs",
        "work" => "works",
        "label" => "labels",
        _ => return None,
    })
}

pub(crate) struct Search<'a> {
    pub kind: &'a str,
    pub query: &'a str,
    /// Only items of this year.
    pub year: Option<i32>,
    /// Only music that credits a name containing this one.
    pub artist: Option<&'a str>,
}

/// Items of one kind of the API that match a name in any language: the whole
/// name first, then its words, then a part of it. Every branch stops early.
pub(crate) async fn search(pool: &PgPool, wanted: &Search<'_>, limit: i64) -> Result<Vec<i32>> {
    let query = wanted.query.trim();
    let Some(kind) = literal(wanted.kind).filter(|_| !query.is_empty()) else {
        return Ok(Vec::new());
    };
    let pattern = format!(
        "%{}%",
        query
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let anime = matches!(wanted.kind, "anime" | "anime_season" | "anime_episode");
    // What every match has to agree with, before any limit. Shows are anime or
    // not; other kinds pass.
    let strict = format!(
        "i.kind='{kind}'
         AND NOT EXISTS (SELECT FROM shows s WHERE s.item_id=i.id AND s.anime<>$2)
         AND ($6::text IS NULL OR left(i.date,4)=$6)
         AND ($7::text IS NULL OR EXISTS (
           SELECT FROM (SELECT artist_credit_id FROM songs WHERE item_id=i.id
             UNION ALL SELECT artist_credit_id FROM albums WHERE item_id=i.id
             UNION ALL SELECT artist_credit_id FROM releases WHERE item_id=i.id) own
           WHERE (SELECT position(fold($7) IN fold(string_agg(
               n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)))
             FROM artist_credit_names n WHERE n.artist_credit_id=own.artist_credit_id)>0))"
    );
    // Other names are of every kind. Read the ones that match first, and then
    // only the items of this kind: the planner would rather read every item of
    // the kind, or every item that a name belongs to.
    let others = match rows(kind) {
        Some(table) => format!(
            "titles t
             CROSS JOIN LATERAL (SELECT FROM {table} k WHERE k.item_id=t.item_id OFFSET 0) k
             CROSS JOIN LATERAL (SELECT * FROM items i WHERE i.id=t.item_id AND {strict}
               OFFSET 0) i
             WHERE"
        ),
        None => format!("titles t JOIN items i ON i.id=t.item_id WHERE {strict} AND"),
    };
    let branch = |tier: &str, before: &str, item: &str, title: &str| {
        format!(
            "(SELECT i.id,{tier} AS tier FROM items i WHERE {before} {item} AND {strict} LIMIT $5)
             UNION ALL
             (SELECT i.id,{tier} FROM {others} {before} {title} LIMIT $5)"
        )
    };
    let exact = branch("0", "", "fold(i.title)=fold($1)", "fold(t.title)=fold($1)");
    let words = "plainto_tsquery('simple',array_to_string(tsvector_to_array(words($1)),' '))";
    // A later way of searching runs only when the ones before found too little.
    let word = branch(
        "1",
        "(SELECT count(*) FROM exact)<$4 AND",
        &format!("words(i.title) @@ {words}"),
        &format!("words(t.title) @@ {words}"),
    );
    // Songs, albums and releases are too many for a search by part of a word.
    let part = match kind {
        "movie" | "show" | "person" | "company" | "collection" | "book" | "artist" => format!(
            "UNION ALL {}",
            branch(
                "2",
                "(SELECT count(*) FROM exact)+(SELECT count(*) FROM word)<$4 AND",
                "lower(i.title) LIKE $3",
                "lower(t.title) LIKE $3",
            )
        ),
        _ => String::new(),
    };
    let sql = format!(
        "WITH exact AS MATERIALIZED ({exact}
         ), word AS MATERIALIZED ({word}
         ), matched AS (
           SELECT id,min(tier) AS tier FROM (
             SELECT * FROM exact UNION ALL SELECT * FROM word {part}) f GROUP BY id
         )
         SELECT m.id FROM matched m JOIN items i ON i.id=m.id
         ORDER BY m.tier,i.popularity DESC NULLS LAST,i.votes DESC NULLS LAST,i.id LIMIT $4"
    );
    // Planned anew each time: a rare word and a common one need different plans.
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .persistent(false)
        .bind(query)
        .bind(anime)
        .bind(pattern)
        .bind(limit)
        .bind(POOL)
        .bind(wanted.year.map(|year| year.to_string()))
        .bind(wanted.artist.map(str::trim).filter(|a| !a.is_empty()))
        .fetch_all(pool)
        .await?)
}
