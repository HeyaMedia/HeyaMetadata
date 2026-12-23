//! Search and lists over `items` and `titles`.

use anyhow::Result;
use sqlx::{AssertSqlSafe, PgPool};

use crate::items;

/// Matches of each way of searching that are ranked.
const POOL: i64 = 500;
/// Names in other languages that are read before their kind is known.
const NAMES: i64 = 5000;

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
    // What every match has to agree with.
    let strict = format!(
        "i.kind='{kind}'
         AND ($6::text IS NULL OR left(i.date,4)=$6)
         AND ($7::text IS NULL OR EXISTS (
           SELECT FROM (SELECT artist_credit_id FROM songs WHERE item_id=i.id
             UNION ALL SELECT artist_credit_id FROM albums WHERE item_id=i.id
             UNION ALL SELECT artist_credit_id FROM releases WHERE item_id=i.id) own
           WHERE (SELECT position(fold($7) IN fold(string_agg(
               n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)))
             FROM artist_credit_names n WHERE n.artist_credit_id=own.artist_credit_id)>0))"
    );
    let branch = |tier: &str, before: &str, item: &str, title: &str| {
        format!(
            "(SELECT i.id,{tier} AS tier FROM items i,q WHERE {before} {item} AND {strict} LIMIT $5)
             UNION ALL
             (SELECT i.id,{tier} FROM (SELECT t.item_id FROM titles t,q WHERE {before} {title}
                LIMIT $8) n JOIN items i ON i.id=n.item_id WHERE {strict} LIMIT $5)"
        )
    };
    let exact = branch("0", "", "fold(i.title)=q.folded", "fold(t.title)=q.folded");
    // A later way of searching runs only when the ones before found too little.
    let word = branch(
        "1",
        "(SELECT count(*) FROM exact)<$4 AND",
        "words(i.title) @@ q.words",
        "words(t.title) @@ q.words",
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
        "WITH q AS (
           SELECT fold($1) AS folded,
             plainto_tsquery('simple',array_to_string(tsvector_to_array(words($1)),' ')) AS words
         ), exact AS MATERIALIZED ({exact}
         ), word AS MATERIALIZED ({word}
         ), matched AS (
           SELECT id,min(tier) AS tier FROM (
             SELECT * FROM exact UNION ALL SELECT * FROM word {part}) f GROUP BY id
         )
         SELECT m.id FROM matched m JOIN items i ON i.id=m.id
         LEFT JOIN shows s ON s.item_id=i.id
         WHERE s.anime IS NULL OR s.anime=$2
         ORDER BY m.tier,i.popularity DESC NULLS LAST,i.votes DESC NULLS LAST,i.id LIMIT $4"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(query)
        .bind(anime)
        .bind(pattern)
        .bind(limit)
        .bind(POOL)
        .bind(wanted.year.map(|year| year.to_string()))
        .bind(wanted.artist.map(str::trim).filter(|a| !a.is_empty()))
        .bind(NAMES)
        .fetch_all(pool)
        .await?)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Sort {
    Title,
    Newest,
    Votes,
}

/// A page of the items of one kind. Only kinds that the catalogue lists have an
/// index for it; music lists artists.
pub(crate) async fn page(
    pool: &PgPool,
    kind: &str,
    sort: Sort,
    offset: i64,
    limit: i64,
) -> Result<Vec<i32>> {
    let order = match sort {
        Sort::Title => "lower(i.title),i.id",
        Sort::Newest => "i.date DESC NULLS LAST,i.id",
        Sort::Votes => "i.votes DESC NULLS LAST,i.id",
    };
    let filter = match kind {
        "tv" => "AND EXISTS (SELECT FROM shows s WHERE s.item_id=i.id AND NOT s.anime)",
        "anime" => "AND EXISTS (SELECT FROM shows s WHERE s.item_id=i.id AND s.anime)",
        _ => "",
    };
    let Some(kind) = literal(kind).filter(|k| {
        matches!(
            *k,
            "movie" | "show" | "person" | "company" | "collection" | "book" | "artist"
        )
    }) else {
        anyhow::bail!("no list of {kind}");
    };
    let sql = format!(
        "SELECT i.id FROM items i WHERE i.kind='{kind}' {filter} ORDER BY {order} OFFSET $1 LIMIT $2"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(offset)
        .bind(limit)
        .fetch_all(pool)
        .await?)
}
