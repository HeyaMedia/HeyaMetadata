//! Search and lists over `items` and `titles`.

use anyhow::Result;
use sqlx::{AssertSqlSafe, PgPool};

use crate::items;

/// Matches of each way of searching that are ranked.
const POOL: i64 = 500;

/// Items of one kind of the API that match a name in any language: the whole
/// name first, then its words, then a part of it.
pub(crate) async fn search(pool: &PgPool, kind: &str, query: &str, limit: i64) -> Result<Vec<i32>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let pattern = format!(
        "%{}%",
        query
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let anime = matches!(kind, "anime" | "anime_season" | "anime_episode");
    // A later way of searching runs only when the ones before found too little.
    Ok(sqlx::query_scalar(
        "WITH q AS (
           SELECT fold($2) AS folded,
             plainto_tsquery('simple',array_to_string(tsvector_to_array(words($2)),' ')) AS words
         ), exact AS MATERIALIZED (
           SELECT i.id FROM q JOIN items i ON i.kind=$1::item_kind AND fold(i.title)=q.folded
           UNION
           SELECT i.id FROM q JOIN titles t ON fold(t.title)=q.folded
             JOIN items i ON i.id=t.item_id AND i.kind=$1::item_kind
         ), word AS MATERIALIZED (
           (SELECT i.id FROM items i,q WHERE (SELECT count(*) FROM exact)<$4
              AND i.kind=$1::item_kind AND words(i.title) @@ q.words LIMIT $5)
           UNION
           (SELECT i.id FROM titles t CROSS JOIN q JOIN items i ON i.id=t.item_id
            WHERE (SELECT count(*) FROM exact)<$4
              AND i.kind=$1::item_kind AND words(t.title) @@ q.words LIMIT $5)
         ), part AS (
           (SELECT i.id FROM items i
            WHERE (SELECT count(*) FROM exact)+(SELECT count(*) FROM word)<$4
              AND i.kind=$1::item_kind AND lower(i.title) LIKE $3 LIMIT $5)
           UNION
           (SELECT i.id FROM titles t JOIN items i ON i.id=t.item_id
            WHERE (SELECT count(*) FROM exact)+(SELECT count(*) FROM word)<$4
              AND i.kind=$1::item_kind AND lower(t.title) LIKE $3 LIMIT $5)
         ), matched AS (
           SELECT id,min(tier) AS tier FROM (
             SELECT id,0 AS tier FROM exact UNION ALL SELECT id,1 FROM word
             UNION ALL SELECT id,2 FROM part) f GROUP BY id
         )
         SELECT m.id FROM matched m JOIN items i ON i.id=m.id
         LEFT JOIN shows s ON s.item_id=i.id
         WHERE s.anime IS NULL OR s.anime=$6
         ORDER BY m.tier,i.popularity DESC NULLS LAST,i.votes DESC NULLS LAST,i.id LIMIT $4",
    )
    .bind(items::kind(kind))
    .bind(query)
    .bind(pattern)
    .bind(limit)
    .bind(POOL)
    .bind(anime)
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
    // The kind is a literal, so that the partial indexes can be used. It comes
    // from this list and never from the request.
    let kind = match items::kind(kind) {
        "movie" => "movie",
        "show" => "show",
        "person" => "person",
        "company" => "company",
        "collection" => "collection",
        "book" => "book",
        "artist" => "artist",
        other => anyhow::bail!("no list of {other}"),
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
