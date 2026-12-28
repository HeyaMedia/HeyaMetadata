//! Which film or season of the catalogue a related anime is. Anime Lists says
//! so by ID. An entry that it puts in several places is left alone.

use super::lists::Lists;
use crate::items;
use anyhow::Result;
use sqlx::PgPool;
use std::collections::BTreeSet;

/// The type of the relation. Its position is the season of a series.
const RELATION: &str = "entry_of";

/// The one film, or the one season, that an entry of AniList is: its kind, its
/// TMDB ID and the season.
fn record(lists: &Lists, anilist: i64) -> Option<(&'static str, String, Option<i32>)> {
    let mut found = BTreeSet::new();
    for entry in lists.of(anilist) {
        for film in &entry.films {
            found.insert(("movie", film.clone(), None));
        }
        if entry.films.is_empty()
            && let (Some(show), Some(season @ 1..)) = (&entry.show, entry.season)
        {
            found.insert(("show", show.clone(), Some(season)));
        }
    }
    (found.len() == 1).then(|| found.pop_first())?
}

/// Link each related anime to its record. Returns how many changed.
pub(super) async fn link(pool: &PgPool, lists: &Lists) -> Result<i64> {
    let entries: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT x.item_id,x.provider,x.value FROM external_ids x
         WHERE x.kind='show' AND x.provider IN ('anilist','anidb')
           AND x.item_id IN (SELECT other_id FROM relations WHERE type LIKE 'related:%')
         ORDER BY x.item_id,x.provider DESC",
    )
    .fetch_all(pool)
    .await?;
    let (mut ids, mut kinds, mut keys, mut seasons) = (vec![], vec![], vec![], vec![]);
    for (item, provider, value) in entries {
        let anilist = match provider.as_str() {
            "anidb" => lists.anilist_of(&value),
            _ => value.parse().ok(),
        };
        if let Some((kind, key, season)) = anilist.and_then(|id| record(lists, id))
            && ids.last() != Some(&item)
        {
            ids.push(item);
            kinds.push(kind);
            keys.push(key);
            seasons.push(season);
        }
    }
    let mut tx = pool.begin().await?;
    let changed: Vec<i32> = sqlx::query_scalar(
        "WITH want AS MATERIALIZED (
           SELECT w.id AS item_id,x.item_id AS other_id,w.season
           FROM unnest($1::int[],$2::text[]::item_kind[],$3::text[],$4::int[]) w(id,kind,key,season)
           JOIN external_ids x ON x.kind=w.kind AND x.provider='tmdb' AND x.value=w.key
           WHERE x.item_id<>w.id
         ), del AS (
           DELETE FROM relations r WHERE r.type=$5 AND NOT EXISTS (SELECT FROM want w
             WHERE w.item_id=r.item_id AND w.other_id=r.other_id)
           RETURNING item_id
         ), ins AS (
           INSERT INTO relations AS r(item_id,other_id,provider,type,position)
           SELECT item_id,other_id,'anime_lists',$5,season FROM want
           ON CONFLICT (item_id,type,other_id,provider) DO UPDATE SET position=excluded.position
             WHERE r.position IS DISTINCT FROM excluded.position
           RETURNING item_id
         )
         SELECT item_id FROM del UNION SELECT item_id FROM ins",
    )
    .bind(ids)
    .bind(kinds)
    .bind(keys)
    .bind(seasons)
    .bind(RELATION)
    .fetch_all(&mut *tx)
    .await?;
    if !changed.is_empty() {
        items::changed_many(&mut tx, &changed).await?;
    }
    tx.commit().await?;
    Ok(i64::try_from(changed.len())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_is_one_film_or_one_season_or_nothing() {
        let lists = Lists::parse(
            br#"[{"anilist_id":1,"type":"MOVIE","themoviedb_id":{"movie":[70]}},
                 {"anilist_id":2,"type":"TV","themoviedb_id":{"tv":80},"season":{"tmdb":2}},
                 {"anilist_id":3,"type":"OVA","themoviedb_id":{"tv":80},"season":{"tmdb":0}},
                 {"anilist_id":4,"type":"MOVIE","themoviedb_id":{"movie":[71,72]}}]"#,
        )
        .unwrap();
        assert_eq!(record(&lists, 1), Some(("movie", "70".into(), None)));
        assert_eq!(record(&lists, 2), Some(("show", "80".into(), Some(2))));
        // Specials and a film in parts name no single record.
        assert_eq!(record(&lists, 3), None);
        assert_eq!(record(&lists, 4), None);
    }
}
