//! What links an item to others beyond its record: the music of a film, and the
//! film of an album.
use aide::axum::{ApiRouter, routing::get_with};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use heya_metadata_api::{Award, Awards, FactItem, FactOrder, FactSource, ItemFacts};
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
const WORKS: [(&str, &[i64]); 5] = [
    ("movie", &[11424]),
    ("show", &[5398426]),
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
    number: Option<String>,
}

/// An entity with its record here, if one has its number.
#[derive(sqlx::FromRow)]
struct Named {
    id: i64,
    name: Option<String>,
    groups: Vec<i64>,
    openlibrary_work: Option<String>,
    uuid: Option<Uuid>,
    kind: Option<String>,
    title: Option<String>,
    date: Option<String>,
}

/// What Wikidata says of this item, once it may show.
async fn wikidata(pool: &PgPool, item: i32, out: &mut ItemFacts) -> Result<()> {
    let subject: Option<(i64, bool)> = sqlx::query_as(
        "SELECT min(w.id),bool_or(e.kind='person') FROM source_rules r, external_ids e JOIN wiki_entities w
           ON e.provider='wikidata' AND e.value='Q'||w.id
              AND w.id=substring(e.value from '^Q([0-9]{1,15})$')::bigint
             OR e.provider='tmdb' AND e.kind='person'
              AND w.tmdb_person=substring(e.value from '^[0-9]{1,9}$')::int
         WHERE r.provider=$2 AND r.public AND e.item_id=$1 HAVING min(w.id)=max(w.id)",
    )
    .bind(item)
    .bind(FACTS)
    .fetch_optional(pool)
    .await?;
    let Some((subject, person)) = subject else {
        return Ok(());
    };
    let mut rows: Vec<FactRow> = sqlx::query_as(
        "WITH own AS (SELECT * FROM wiki_facts WHERE subject=$1)
         SELECT subject,type AS kind,object,year,work,people,number,position FROM own
         UNION ALL SELECT a.subject,a.type,a.object,a.year,a.work,a.people,a.number,a.position
           FROM wiki_facts a WHERE a.type='author'
             AND a.subject IN(SELECT object FROM own WHERE type='based_on')
         ORDER BY subject,position",
    )
    .bind(subject)
    .fetch_all(pool)
    .await?;
    // A title can name a recipient or nominee whose own record omits the
    // award or its year. Never infer a recipient from a crew credit.
    if person {
        let mentions: Vec<FactRow> = sqlx::query_as(
            "SELECT $1::bigint AS subject,type AS kind,object,year,subject AS work,
                    '{}'::bigint[] AS people,NULL::text AS number
             FROM wiki_facts WHERE people @> ARRAY[$1::bigint] AND type IN ('won','nominated')
               AND subject<>$1 ORDER BY subject,position",
        )
        .bind(subject)
        .fetch_all(pool)
        .await?;
        for mention in mentions {
            if let Some(prize) = rows.iter_mut().find(|row| {
                row.kind == mention.kind
                    && row.object == mention.object
                    && row.work == mention.work
                    && (row.year == mention.year || row.year.is_none() || mention.year.is_none())
            }) {
                prize.year = prize.year.or(mention.year);
            } else {
                rows.push(mention);
            }
        }
    }
    if rows.is_empty() {
        return Ok(());
    }
    // Only explicit consecutive ordinals are neighbors. Our cache can hold
    // part of a series, so its size is not the number of installments.
    let mut series: Vec<(i64, Option<u32>)> = rows
        .iter()
        .filter(|r| r.subject == subject && r.kind == "part_of" && r.object != subject)
        .map(|r| (r.object, ordinal(r.number.as_deref())))
        .collect();
    if !series.is_empty()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM relations r JOIN items i ON i.id=r.item_id
            WHERE r.other_id=$1 AND r.type='member' AND r.provider='tmdb' AND i.kind='collection')",
        )
        .bind(item)
        .fetch_one(pool)
        .await?
    {
        series.clear();
    }
    let members: Vec<(i64, i64, String)> = if series.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "SELECT object,subject,number FROM wiki_facts
             WHERE type='part_of' AND object=ANY($1) AND number IS NOT NULL AND subject<>$2",
        )
        .bind(series.iter().map(|(id, _)| *id).collect::<Vec<_>>())
        .bind(subject)
        .fetch_all(pool)
        .await?
    };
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
    ids.extend(members.iter().map(|(_, id, _)| *id));
    ids.sort_unstable();
    ids.dedup();
    let named: Vec<Named> = sqlx::query_as(
        "SELECT w.id,w.name,w.groups,w.openlibrary_work,i.uuid,i.kind::text AS kind,i.title,i.date
         FROM wiki_entities w LEFT JOIN LATERAL (
           SELECT min(e.item_id) AS id FROM external_ids e
           WHERE e.provider='wikidata' AND e.kind IN('movie','show','person','book') AND e.value='Q'||w.id
             OR e.provider='tmdb' AND e.kind='person' AND e.value=w.tmdb_person::text
             OR e.provider='openlibrary_work' AND e.kind='book' AND e.value=w.openlibrary_work
           HAVING min(e.item_id)=max(e.item_id)) found ON true
         LEFT JOIN items i ON i.id=found.id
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
            openlibrary_work: row.openlibrary_work.clone(),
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
    out.orders = series
        .into_iter()
        .filter_map(|(id, position)| {
            let neighbor = |n: u32| {
                let mut candidates = members.iter().filter(|(series, _, number)| {
                    *series == id && ordinal(Some(number)) == Some(n)
                });
                let (_, other, _) = candidates.next()?;
                if candidates.next().is_some() {
                    return None;
                }
                thing(*other, "other")
            };
            Some(FactOrder {
                franchise: thing(id, "collection")?,
                position,
                previous: position.and_then(|n| n.checked_sub(1)).and_then(neighbor),
                next: position.and_then(|n| n.checked_add(1)).and_then(neighbor),
            })
        })
        .collect();
    out.awards = awards(subject, &rows, &named, thing);
    out.sources.push(FactSource {
        facts: "wikidata".into(),
        name: "Wikidata".into(),
        url: format!("https://www.wikidata.org/wiki/Q{subject}"),
        license: "CC0".into(),
    });
    Ok(())
}

fn ordinal(number: Option<&str>) -> Option<u32> {
    number?.parse().ok().filter(|n| *n > 0)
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
            number: None,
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
            openlibrary_work: None,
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
