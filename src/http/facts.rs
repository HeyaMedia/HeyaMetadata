//! What links an item to others beyond its record: the music of a film, and the
//! film of an album.
use aide::axum::{ApiRouter, routing::get_with};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use heya_metadata_api::{Award, Awards, FactItem, FactSource, ItemFacts};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::{PgPool, types::Json as Columns};
use std::collections::HashMap;
use uuid::Uuid;

use super::{ApiError, shared};
use crate::catalog::{access, more::wikidata::FACTS};

/// MusicBrainz' type of an album with the music of a film, a series or a game.
const SOUNDTRACK: &str = "22a628ad-c082-3c4f-b1b6-d41665107b88";

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/items/{id}/facts",
        get_with(read, |op| {
            shared::open("Catalog", op)
                .id("itemFacts")
                .summary("Read what links an item to others")
                .description("The soundtracks of a film or a series, its prizes, the work behind it and its places, the films and series of an album, and the prizes of a person. An `id` names a record of this service. A list without entries is left out. Reads saved data only.")
                .response::<200, Json<ItemFacts>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
struct FactsOf {
    id: Uuid,
}

async fn read(
    State(pool): State<PgPool>,
    Path(item): Path<FactsOf>,
) -> Result<Json<ItemFacts>, ApiError> {
    facts(&pool, item.id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))
}

async fn facts(pool: &PgPool, id: Uuid) -> Result<Option<ItemFacts>> {
    let id = access::open_id(pool, id).await?;
    let item: Option<(i32, String)> =
        sqlx::query_as("SELECT id,kind::text FROM items WHERE uuid=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some((item, kind)) = item else {
        return Ok(None);
    };
    let mut out = ItemFacts {
        item_id: id,
        ..Default::default()
    };
    match kind.as_str() {
        "movie" | "show" => out.soundtracks = soundtracks(pool, item).await?,
        "album" => out.soundtrack_of = films(pool, item).await?,
        _ => {}
    }
    if !out.soundtracks.is_empty() || !out.soundtrack_of.is_empty() {
        out.sources.push(FactSource {
            facts: "soundtracks".into(),
            name: "MusicBrainz".into(),
            url: "https://musicbrainz.org/".into(),
            license: "CC0".into(),
        });
    }
    if matches!(kind.as_str(), "movie" | "show" | "person") {
        wikidata(pool, item, &mut out).await?;
    }
    Ok(Some(out))
}

/// Families of prizes by what Wikidata says a prize is or belongs to, the best
/// known first.
const FAMILIES: [(&str, &[i64]); 14] = [
    ("oscar", &[19020]),
    ("palme_dor", &[179808]),
    ("golden_lion", &[209459]),
    ("golden_bear", &[154590]),
    ("emmy", &[1044427]),
    ("golden_globe", &[1011547]),
    ("bafta", &[732997, 1369077]),
    ("grammy", &[41254]),
    ("screen_actors_guild", &[268200]),
    ("cesar", &[174389]),
    ("annie", &[566905]),
    ("saturn", &[105447]),
    ("hugo", &[188914]),
    ("peabody", &[838121]),
];
/// What a work is, by the same.
const WORKS: [(&str, &[i64]); 3] = [
    (
        "comic",
        &[1004, 21198342, 1760610, 14406742, 74262765, 838795, 725377],
    ),
    ("game", &[7889, 7058673]),
    (
        "book",
        &[
            571, 7725634, 8261, 47461344, 49084, 277759, 1667921, 25379, 104213567, 149537,
        ],
    ),
];

fn of_group(all: &[(&'static str, &[i64])], id: i64, groups: &[i64]) -> Option<&'static str> {
    let found = all
        .iter()
        .find(|(_, ids)| ids.iter().any(|one| *one == id || groups.contains(one)));
    found.map(|(word, _)| *word)
}

#[derive(sqlx::FromRow)]
struct FactRow {
    subject: i64,
    kind: String,
    object: i64,
    year: Option<i16>,
    work: Option<i64>,
    people: Vec<i64>,
}

/// An entity with its record here, if one has its number.
#[derive(sqlx::FromRow)]
struct Named {
    id: i64,
    name: Option<String>,
    groups: Vec<i64>,
    uuid: Option<Uuid>,
    kind: Option<String>,
    title: Option<String>,
    date: Option<String>,
}

/// What Wikidata says of this item, once it may show.
async fn wikidata(pool: &PgPool, item: i32, out: &mut ItemFacts) -> Result<()> {
    let subject: Option<i64> = sqlx::query_scalar(
        "SELECT w.id FROM source_rules r, external_ids e JOIN wiki_entities w
           ON e.provider='wikidata' AND e.value='Q'||w.id
              AND w.id=substring(e.value from '^Q([0-9]{1,15})$')::bigint
             OR e.provider='tmdb' AND e.kind='person'
              AND w.tmdb_person=substring(e.value from '^[0-9]{1,9}$')::int
         WHERE r.provider=$2 AND r.public AND e.item_id=$1 ORDER BY w.id LIMIT 1",
    )
    .bind(item)
    .bind(FACTS)
    .fetch_optional(pool)
    .await?;
    let Some(subject) = subject else {
        return Ok(());
    };
    let rows: Vec<FactRow> = sqlx::query_as(
        "WITH own AS (SELECT * FROM wiki_facts WHERE subject=$1)
         SELECT subject,type AS kind,object,year,work,people,position FROM own
         UNION ALL SELECT a.subject,a.type,a.object,a.year,a.work,a.people,a.position
           FROM wiki_facts a WHERE a.type='author'
             AND a.subject IN(SELECT object FROM own WHERE type='based_on')
         ORDER BY subject,position",
    )
    .bind(subject)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<i64> = rows
        .iter()
        .flat_map(|row| {
            row.people
                .iter()
                .copied()
                .chain([row.object])
                .chain(row.work)
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let named: Vec<Named> = sqlx::query_as(
        "SELECT w.id,w.name,w.groups,i.uuid,i.kind::text AS kind,i.title,i.date
         FROM wiki_entities w LEFT JOIN LATERAL (
           SELECT i.* FROM external_ids e JOIN items i ON i.id=e.item_id
           WHERE e.provider='wikidata' AND e.kind IN('movie','show') AND e.value='Q'||w.id
             OR e.provider='tmdb' AND e.kind='person' AND e.value=w.tmdb_person::text
           ORDER BY i.id LIMIT 1) i ON true
         WHERE w.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let named: HashMap<i64, Named> = named.into_iter().map(|row| (row.id, row)).collect();
    // Without a name there is nothing to show yet.
    let thing = |id: i64, or: &str| -> Option<FactItem> {
        let row = named.get(&id)?;
        Some(FactItem {
            id: row.uuid,
            kind: row
                .kind
                .clone()
                .unwrap_or_else(|| of_group(&WORKS, id, &row.groups).unwrap_or(or).into()),
            title: row.title.clone().or_else(|| row.name.clone())?,
            date: row.date.clone(),
            people: Vec::new(),
        })
    };
    let list = |kind: &str, or: &str| -> Vec<FactItem> {
        let mut seen = std::collections::HashSet::new();
        rows.iter()
            .filter(|row| row.subject == subject && row.kind == kind && row.object != subject)
            .filter(|row| seen.insert(row.object))
            .filter_map(|row| {
                let mut item = thing(row.object, or)?;
                item.people = rows
                    .iter()
                    .filter(|author| author.subject == row.object && author.kind == "author")
                    .filter_map(|author| thing(author.object, "person"))
                    .collect();
                Some(item)
            })
            .collect()
    };
    out.based_on = list("based_on", "other");
    out.filmed_in = list("filmed_in", "place");
    out.set_in = list("set_in", "place");
    out.set_in.extend(list("period", "time"));
    out.awards = awards(subject, &rows, &named, thing);
    out.sources.push(FactSource {
        facts: "wikidata".into(),
        name: "Wikidata".into(),
        url: format!("https://www.wikidata.org/wiki/Q{subject}"),
        license: "CC0".into(),
    });
    Ok(())
}

fn awards(
    subject: i64,
    rows: &[FactRow],
    named: &HashMap<i64, Named>,
    thing: impl Fn(i64, &str) -> Option<FactItem>,
) -> Option<Awards> {
    let of = |kind: &'static str| {
        rows.iter()
            .filter(move |row| row.subject == subject && row.kind == kind)
    };
    // The nomination for a prize that it won.
    let same = |a: &FactRow, b: &FactRow| {
        a.object == b.object
            && (a.year == b.year || a.year.is_none() || b.year.is_none())
            && (a.work == b.work || a.work.is_none() || b.work.is_none())
            && (a.people.is_empty()
                || b.people.is_empty()
                || a.people.iter().any(|one| b.people.contains(one)))
    };
    let won: Vec<&FactRow> = of("won").collect();
    let lost: Vec<&FactRow> = of("nominated")
        .filter(|row| !won.iter().any(|prize| same(prize, row)))
        .collect();
    let mut list: Vec<Award> = won
        .iter()
        .chain(&lost)
        .filter_map(|row| {
            let award = named.get(&row.object)?;
            Some(Award {
                name: award.name.clone()?,
                family: of_group(&FAMILIES, award.id, &award.groups).map(Into::into),
                won: row.kind == "won",
                year: row.year.map(Into::into),
                work: row.work.and_then(|id| thing(id, "other")),
                people: row
                    .people
                    .iter()
                    .filter_map(|id| thing(*id, "person"))
                    .collect(),
            })
        })
        .collect();
    let won = list.iter().filter(|award| award.won).count();
    let all = list.len();
    let rank = |award: &Award| {
        let family = award.family.as_deref();
        FAMILIES
            .iter()
            .position(|(word, _)| Some(*word) == family)
            .unwrap_or(FAMILIES.len())
    };
    list.sort_by_key(|award| (std::cmp::Reverse(award.year), !award.won, rank(award)));
    list.truncate(100);
    (all > 0).then_some(Awards {
        won: won as u32,
        nominated: all as u32,
        list,
    })
}

/// Albums of the type that lead to the title's page at IMDb. A single or a
/// score book leads there too, so the type decides.
async fn soundtracks(pool: &PgPool, item: i32) -> Result<Vec<FactItem>> {
    let rows: Vec<Columns<FactItem>> = sqlx::query_scalar(
        "SELECT json_build_object('id',a.uuid,'kind','album','title',a.title,'date',a.date,
           'people',(SELECT coalesce(json_agg(json_build_object('id',p.uuid,'kind','artist',
               'title',coalesce(n.name,p.title)) ORDER BY n.position),'[]')
             FROM artist_credit_names n JOIN items p ON p.id=n.artist_id
             WHERE n.artist_credit_id=l.artist_credit_id))
         FROM external_ids e
         JOIN websites w ON w.url='https://www.imdb.com/title/'||e.value||'/'
           AND w.type='IMDb' AND w.provider='musicbrainz'
         JOIN items a ON a.id=w.item_id AND a.kind='album' JOIN albums l ON l.item_id=a.id
         WHERE e.item_id=$1 AND e.provider='imdb'
           AND EXISTS(SELECT FROM terms t WHERE t.id=ANY(l.other_type_ids) AND t.code=$2)
         ORDER BY a.date NULLS LAST,a.id LIMIT 100",
    )
    .bind(item)
    .bind(SOUNDTRACK)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

/// The other way round.
async fn films(pool: &PgPool, album: i32) -> Result<Vec<FactItem>> {
    let rows: Vec<Columns<FactItem>> = sqlx::query_scalar(
        "SELECT json_build_object('id',i.uuid,'kind',i.kind,'title',i.title,'date',i.date)
         FROM albums l JOIN websites w ON w.item_id=l.item_id AND w.type='IMDb'
           AND w.provider='musicbrainz'
         JOIN external_ids e ON e.provider='imdb' AND e.kind IN('movie','show')
           AND 'https://www.imdb.com/title/'||e.value||'/'=w.url
           AND e.value=substring(w.url from 'title/(tt[0-9]+)/')
         JOIN items i ON i.id=e.item_id
         WHERE l.item_id=$1
           AND EXISTS(SELECT FROM terms t WHERE t.id=ANY(l.other_type_ids) AND t.code=$2)
         ORDER BY i.date NULLS LAST,i.id LIMIT 100",
    )
    .bind(album)
    .bind(SOUNDTRACK)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prize_that_was_won_is_there_once_and_the_newest_first() {
        let row = |kind: &str, object, year, people: &[i64]| FactRow {
            subject: 1,
            kind: kind.into(),
            object,
            year,
            work: None,
            people: people.into(),
        };
        let rows = [
            row("won", 10, Some(2011), &[5]),
            row("nominated", 10, Some(2011), &[5, 6]),
            // Somebody else in the same category.
            row("nominated", 10, Some(2011), &[7]),
            row("nominated", 11, Some(2012), &[]),
            row("nominated", 12, None, &[]),
        ];
        let named = |id: i64, name: Option<&str>, groups: &[i64]| Named {
            id,
            name: name.map(Into::into),
            groups: groups.into(),
            uuid: None,
            kind: None,
            title: None,
            date: None,
        };
        let names = HashMap::from([
            (
                10,
                named(10, Some("Academy Award for Best Sound"), &[4, 19020]),
            ),
            (11, named(11, Some("Another"), &[])),
            (12, named(12, None, &[])),
        ]);
        let found = awards(1, &rows, &names, |_, _| None).unwrap();
        assert_eq!((found.won, found.nominated), (1, 3));
        let list: Vec<_> = found
            .list
            .iter()
            .map(|a| (&*a.name, a.won, a.year))
            .collect();
        let sound = "Academy Award for Best Sound";
        assert_eq!(
            list,
            [
                ("Another", false, Some(2012)),
                (sound, true, Some(2011)),
                (sound, false, Some(2011))
            ]
        );
        assert_eq!(found.list[1].family.as_deref(), Some("oscar"));
        assert!(awards(2, &rows, &names, |_, _| None).is_none());
    }
}
