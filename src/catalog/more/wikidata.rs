//! Wikidata's facts about films, series and people: prizes, the book behind a
//! title, places and franchises. The service has asked for these entities
//! already, for their names, and kept the whole answers. So the facts come out
//! of those, and Wikidata is only asked for the names of what they mention.

use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;
use std::{collections::BTreeMap, time::Duration};

use super::{
    Canary, Manners, Proof, Read, Reader, Record, Request, Target, contract::Checked, run,
};
use crate::movies::{self, Provider};

pub(crate) const FACTS: &str = "wikidata_facts";

/// Raise it to read all kept answers again.
const VERSION: i16 = 2;
/// Wikidata allows 50. Whole entities are large.
const NAMES: i64 = 50;
const WHOLE: i64 = 10;
/// Requests in one round, which comes every ten minutes.
const REQUESTS: usize = 200;
const AGAIN_AFTER_DAYS: i32 = 90;

/// One entity, by its number.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Entity {
    pub id: i64,
    pub name: Option<String>,
    pub openlibrary_work: Option<String>,
    pub tmdb_person: Option<i32>,
    pub groups: Vec<i64>,
    pub facts: Vec<Fact>,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Fact {
    pub kind: &'static str,
    pub object: i64,
    pub year: Option<i16>,
    pub work: Option<i64>,
    pub number: Option<String>,
    pub people: Vec<i64>,
}

pub(super) struct WikidataFacts;

impl Reader for WikidataFacts {
    fn provider(&self) -> &'static str {
        FACTS
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 1500,
            jobs_a_day: None,
            keep_days: None,
            again_after_days: AGAIN_AFTER_DAYS,
        }
    }

    /// No item is asked for by itself. `round` does it.
    fn sections(&self) -> &'static [&'static str] {
        &[]
    }

    fn secret(&self) -> Option<String> {
        Some(String::new())
    }

    fn keyed(&self) -> bool {
        false
    }

    fn not_found_is_missing(&self) -> bool {
        false
    }

    /// The title holds the entities, as `Q1|Q2`.
    fn ask(&self, target: &Target, _: Option<&str>, _: &str) -> Option<Request> {
        let whole = target.section == "whole";
        let query = [
            ("action", "wbgetentities"),
            ("ids", &target.title),
            ("props", if whole { "labels|claims" } else { "labels" }),
            ("languages", "en"),
            ("languagefallback", "1"),
            ("format", "json"),
            ("formatversion", "2"),
            ("maxlag", "5"),
        ];
        Some(Request {
            host: "www.wikidata.org",
            path: "/w/api.php".into(),
            query: query.map(|(name, value)| (name, value.to_owned())).into(),
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        match entities(&target.title, body) {
            Ok(entities) => {
                let mut record = Record::new(Proof::Id, "entities".into(), "Wikidata".into());
                record.entities = entities;
                (record.expected, record.filled) = (1, 1);
                Read::Record(Box::new(record))
            }
            Err(why) => Read::Broken(why),
        }
    }

    /// Its answers go to the tables at once.
    fn kept(&self, body: &[u8]) -> Vec<u8> {
        body[..body.len().min(1000)].to_vec()
    }

    /// Each round reads many anyway.
    fn canaries(&self) -> Vec<Canary> {
        Vec::new()
    }
}

fn number(id: &str) -> Option<i64> {
    id.strip_prefix('Q')?.parse().ok().filter(|n| *n > 0)
}

/// The answer to a question for these entities. Each must be there.
fn entities(asked: &str, body: &[u8]) -> Checked<Vec<Entity>> {
    let answer: Value = serde_json::from_slice(body).map_err(|_| "the answer is no JSON")?;
    let found = answer["entities"]
        .as_object()
        .ok_or("the field entities is no object")?;
    asked
        .split('|')
        .map(|id| {
            // One that was merged comes under the number of the other.
            let entity = found
                .get(id)
                .or_else(|| found.values().find(|e| e["redirects"]["from"] == id))
                .ok_or("an entity is not there")?;
            let id = number(id).ok_or("a number is wrong")?;
            Ok(if entity.get("missing").is_some() {
                Entity {
                    id,
                    ..Default::default()
                }
            } else {
                entity_of(id, entity)
            })
        })
        .collect()
}

/// The value of a statement, when it is one that counts and is known.
fn statements<'a>(entity: &'a Value, property: &str) -> impl Iterator<Item = &'a Value> {
    let rows = entity["claims"][property].as_array();
    rows.into_iter()
        .flatten()
        .filter(|row| row["rank"] != "deprecated")
}

fn object(snak: &Value) -> Option<i64> {
    number(snak["datavalue"]["value"]["id"].as_str()?)
}

fn objects(row: &Value, qualifier: &str) -> Vec<i64> {
    let rows = row["qualifiers"][qualifier].as_array();
    rows.into_iter().flatten().filter_map(object).collect()
}

fn entity_of(id: i64, entity: &Value) -> Entity {
    let all = |property: &'static str| {
        statements(entity, property).filter_map(|row| object(&row["mainsnak"]))
    };
    let mut groups: Vec<i64> = all("P31").chain(all("P361")).collect();
    groups.sort_unstable();
    groups.dedup();
    let mut facts: Vec<Fact> = Vec::new();
    for (property, kind) in [
        ("P166", "won"),
        ("P1411", "nominated"),
        ("P144", "based_on"),
        ("P915", "filmed_in"),
        ("P840", "set_in"),
        ("P2408", "period"),
        ("P179", "part_of"),
        ("P50", "author"),
    ] {
        for row in statements(entity, property) {
            let Some(object) = object(&row["mainsnak"]) else {
                continue;
            };
            let word = |qualifier: &str| {
                let value = &row["qualifiers"][qualifier][0]["datavalue"]["value"];
                value.as_str().or(value["time"].as_str())
            };
            let prize = matches!(kind, "won" | "nominated");
            let fact = Fact {
                kind,
                object,
                // As `+2011-02-27T00:00:00Z`.
                year: word("P585")
                    .filter(|_| prize)
                    .and_then(|time| time.get(1..5)?.parse().ok()),
                work: objects(row, "P1686").first().copied().filter(|_| prize),
                number: word("P1545")
                    .filter(|n| kind == "part_of" && n.len() <= 20)
                    .map(str::to_owned),
                people: match kind {
                    "won" => objects(row, "P1346"),
                    "nominated" => objects(row, "P2453"),
                    _ => Vec::new(),
                },
            };
            if !facts.contains(&fact) {
                facts.push(fact);
            }
        }
    }
    let unique = |property| {
        let mut ids = statements(entity, property)
            .filter_map(|row| row["mainsnak"]["datavalue"]["value"].as_str());
        let id = ids.next()?;
        ids.all(|other| other == id).then_some(id)
    };
    let openlibrary_work = unique("P648").filter(|key| {
        key.strip_prefix("OL")
            .and_then(|s| s.strip_suffix('W'))
            .is_some_and(|n| {
                !n.is_empty() && n.len() <= 15 && n.bytes().all(|b| b.is_ascii_digit())
            })
    });
    // With `formatversion=2` or without, and with a fallback language.
    let name = entity["labels"]["en"]["value"].as_str().or_else(|| {
        let labels = entity["labels"].as_object()?;
        let named = |tag: &str| labels.get(tag)?["value"].as_str();
        named("mul").or_else(|| labels.values().find_map(|label| label["value"].as_str()))
    });
    Entity {
        id,
        name: name
            .map(|name| name.trim().chars().take(500).collect::<String>())
            .filter(|name| !name.is_empty()),
        openlibrary_work: openlibrary_work.map(str::to_owned),
        tmdb_person: unique("P4985")
            .and_then(|id| id.parse().ok())
            .filter(|n| *n > 0),
        groups,
        facts,
    }
}

/// Read new kept answers, then ask for what they mention.
pub(super) async fn round(pool: &PgPool, provider: &Provider) -> Result<()> {
    while kept(pool).await? > 0 {}
    for _ in 0..REQUESTS {
        if !ask(pool, provider).await? {
            break;
        }
    }
    Ok(())
}

/// Read some answers that are new or that an older version read.
async fn kept(pool: &PgPool) -> Result<usize> {
    let rows: Vec<(i32, String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.id,s.key,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         LEFT JOIN wiki_reads r ON r.source_id=s.id
         WHERE s.provider='wikidata' AND s.section IN('movie','tv','anime','person')
           AND s.state='ready'
           AND (r.source_id IS NULL OR r.version<$1 OR a.received_at>r.read_at)
         ORDER BY s.id LIMIT 100",
    )
    .bind(VERSION)
    .fetch_all(pool)
    .await?;
    let mut found = Vec::new();
    for (source, key, body) in &rows {
        let read = || -> Option<Entity> {
            let body = crate::sources::unpack(body).ok()?;
            let answer: Value = serde_json::from_slice(&body).ok()?;
            let all = answer["entities"].as_object()?;
            let entity = all
                .get(key)
                .or_else(|| all.values().next().filter(|_| all.len() == 1))?;
            Some(entity_of(number(key)?, entity))
        };
        match read() {
            Some(entity) => found.push(entity),
            None => tracing::warn!(source, "could not read a kept answer of Wikidata"),
        }
    }
    let mut tx = pool.begin().await?;
    save(&mut tx, &found, true).await?;
    sqlx::query(
        "INSERT INTO wiki_reads(source_id,version) SELECT unnest($1::int[]),$2
         ON CONFLICT(source_id) DO UPDATE SET version=excluded.version,read_at=now()",
    )
    .bind(rows.iter().map(|row| row.0).collect::<Vec<_>>())
    .bind(VERSION)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows.len())
}

/// Send one request. False when there is nothing to ask, or the source rests.
async fn ask(pool: &PgPool, provider: &Provider) -> Result<bool> {
    let due: Vec<(i64, bool)> = sqlx::query_as(
        "WITH first AS (SELECT whole FROM wiki_entities
             WHERE asked_at IS NULL OR asked_at<now()-make_interval(days=>$3)
             ORDER BY asked_at NULLS FIRST,whole DESC,id LIMIT 1)
         SELECT e.id,e.whole FROM wiki_entities e JOIN first USING(whole)
         WHERE e.asked_at IS NULL OR e.asked_at<now()-make_interval(days=>$3)
         ORDER BY e.asked_at NULLS FIRST,e.id
         LIMIT (SELECT CASE WHEN whole THEN $1 ELSE $2 END FROM first)",
    )
    .bind(WHOLE)
    .bind(NAMES)
    .bind(AGAIN_AFTER_DAYS)
    .fetch_all(pool)
    .await?;
    let Some((_, whole)) = due.first().copied() else {
        return Ok(false);
    };
    let closed: Option<bool> =
        sqlx::query_scalar("SELECT closed_at IS NOT NULL FROM source_rules WHERE provider=$1")
            .bind(FACTS)
            .fetch_optional(pool)
            .await?;
    if closed.unwrap_or(true) || !movies::turn(pool, FACTS, Duration::from_secs(60)).await? {
        return Ok(false);
    }
    let ids: Vec<String> = due.iter().map(|(id, _)| format!("Q{id}")).collect();
    let target = Target {
        section: if whole { "whole" } else { "names" }.into(),
        title: ids.join("|"),
        ..Default::default()
    };
    let Some(request) = WikidataFacts.ask(&target, None, "") else {
        return Ok(false);
    };
    let answer = provider.fetch(&request).await;
    let verdict = run::judge(&WikidataFacts, &target, None, answer.as_ref());
    let body = answer.map(|a| a.body).unwrap_or_default();
    let mut tx = pool.begin().await?;
    run::health(
        &mut tx,
        &WikidataFacts,
        &target.section,
        &ids[0],
        &verdict,
        &body,
    )
    .await?;
    let good = if let run::Verdict::Record(record) = &verdict {
        save(&mut tx, &record.entities, whole).await?;
        true
    } else {
        false
    };
    tx.commit().await?;
    Ok(good)
}

/// Keep what these entities are. Whole ones replace their facts as well.
async fn save(tx: &mut sqlx::PgConnection, all: &[Entity], whole: bool) -> Result<()> {
    // Several items can have one entity.
    let all: BTreeMap<i64, &Entity> = all.iter().map(|entity| (entity.id, entity)).collect();
    let groups = |ids: &[i64]| {
        format!(
            "{{{}}}",
            ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
        )
    };
    sqlx::query(
        "INSERT INTO wiki_entities(id,name,tmdb_person,groups,whole,asked_at,openlibrary_work)
         SELECT id,name,tmdb,groups::bigint[],$5,now(),work
         FROM unnest($1::bigint[],$2::text[],$3::int[],$4::text[],$6::text[]) w(id,name,tmdb,groups,work)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name,asked_at=now(),
           whole=wiki_entities.whole OR excluded.whole,
           openlibrary_work=CASE WHEN $5 THEN excluded.openlibrary_work ELSE wiki_entities.openlibrary_work END,
           tmdb_person=CASE WHEN $5 THEN excluded.tmdb_person ELSE wiki_entities.tmdb_person END,
           groups=CASE WHEN $5 THEN excluded.groups ELSE wiki_entities.groups END",
    )
    .bind(all.keys().copied().collect::<Vec<_>>())
    .bind(all.values().map(|e| &e.name).collect::<Vec<_>>())
    .bind(all.values().map(|e| e.tmdb_person).collect::<Vec<_>>())
    .bind(all.values().map(|e| groups(&e.groups)).collect::<Vec<_>>())
    .bind(whole)
    .bind(all.values().map(|e| &e.openlibrary_work).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    if !whole {
        return Ok(());
    }
    // A changed statement keeps its position. Remove only trailing rows and
    // positions whose type changed.
    sqlx::query(
        "DELETE FROM wiki_facts f USING unnest($1::bigint[],$2::text[]) w(id,kinds)
         WHERE f.subject=w.id AND f.type IS DISTINCT FROM (string_to_array(w.kinds,','))[f.position+1]",
    )
    .bind(all.keys().copied().collect::<Vec<_>>())
    .bind(all.values().map(|e| e.facts.iter().map(|f| f.kind).collect::<Vec<_>>().join(",")).collect::<Vec<_>>())
    .execute(&mut *tx).await?;
    let rows: Vec<(i64, i16, &Fact)> = all
        .values()
        .flat_map(|e| (0i16..).zip(&e.facts).map(|(n, fact)| (e.id, n, fact)))
        .collect();
    sqlx::query(
        "INSERT INTO wiki_facts(subject,position,type,object,year,work,number,people)
         SELECT s,p,t,o,y,w,n,people::bigint[] FROM unnest($1::bigint[],$2::smallint[],$3::text[],
           $4::bigint[],$5::smallint[],$6::bigint[],$7::text[],$8::text[]) f(s,p,t,o,y,w,n,people)
         ON CONFLICT(subject,type,position) DO UPDATE SET object=excluded.object,
           year=excluded.year,work=excluded.work,number=excluded.number,people=excluded.people
         WHERE (wiki_facts.object,wiki_facts.year,wiki_facts.work,wiki_facts.number,wiki_facts.people)
           IS DISTINCT FROM (excluded.object,excluded.year,excluded.work,excluded.number,excluded.people)",
    )
    .bind(rows.iter().map(|row| row.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| row.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| row.2.kind).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| row.2.object).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| row.2.year).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| row.2.work).collect::<Vec<_>>())
    .bind(rows.iter().map(|row| &row.2.number).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|row| groups(&row.2.people))
            .collect::<Vec<_>>(),
    )
    .execute(&mut *tx)
    .await?;
    // Only expand the batch we just read, including a person's awards.
    sqlx::query(
        "WITH batch AS (SELECT * FROM wiki_facts WHERE subject=ANY($1))
         INSERT INTO wiki_entities(id,whole)
         SELECT id,bool_or(whole) FROM (
             SELECT object AS id,type IN('won','nominated','based_on','author') AS whole FROM batch
             UNION ALL SELECT work,false FROM batch WHERE work IS NOT NULL
             UNION ALL SELECT unnest(people),true FROM batch) w
         GROUP BY id ORDER BY id
         ON CONFLICT(id) DO UPDATE SET whole=true,asked_at=NULL
           WHERE excluded.whole AND NOT wiki_entities.whole",
    )
    .bind(all.keys().copied().collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn thing(id: i64) -> Value {
        json!({"datavalue": {"value": {"id": format!("Q{id}")}}})
    }

    #[test]
    fn a_title_has_its_prizes_with_people_and_its_place_in_a_series() {
        let time = json!([{"datavalue": {"value": {"time": "+2011-02-27T00:00:00Z"}}}]);
        let entity = json!({"labels": {"en": {"value": " Harbour "}}, "claims": {
            "P31": [{"mainsnak": thing(5)}],
            "P166": [
                {"mainsnak": thing(10), "rank": "normal", "qualifiers": {"P585": time, "P1346": [thing(20), thing(21)]}},
                {"mainsnak": thing(11), "rank": "deprecated"},
                {"mainsnak": {"snaktype": "novalue"}, "rank": "normal"}],
            "P144": [{"mainsnak": thing(12), "rank": "normal"}, {"mainsnak": thing(12), "rank": "normal"}],
            "P179": [{"mainsnak": thing(13), "rank": "normal",
                "qualifiers": {"P1545": [{"datavalue": {"value": "2"}}]}}]}});
        let found = entity_of(1, &entity);
        assert_eq!(found.name.as_deref(), Some("Harbour"));
        assert_eq!(found.groups, [5]);
        assert_eq!(found.facts.len(), 3, "{:?}", found.facts);
        assert_eq!(found.facts[0].year, Some(2011));
        assert_eq!(found.facts[0].people, [20, 21]);
        assert_eq!(
            (found.facts[1].kind, found.facts[1].object),
            ("based_on", 12)
        );
        assert_eq!(found.facts[2].number.as_deref(), Some("2"));
    }

    #[test]
    fn edition_ids_and_conflicting_ids_are_not_work_or_person_links() {
        let id = |value: &str| json!({"mainsnak":{"datavalue":{"value":value}}});
        for ids in [
            vec![id("OL12M")],
            vec![id("OL1W"), id("OL2W")],
            vec![id("OLW")],
        ] {
            let item = entity_of(1, &json!({"claims":{"P648":ids,"P4985":[id("1"),id("2")]}}));
            assert!(item.openlibrary_work.is_none());
            assert!(item.tmdb_person.is_none());
        }
    }

    #[test]
    fn every_entity_must_be_in_the_answer() {
        let body = json!({"entities": {
            "Q1": {"labels": {"en": {"value": "One", "language": "en"}}},
            "Q3": {"redirects": {"from": "Q2", "to": "Q3"}, "labels": {"en": {"value": "Three"}},
                "claims": {"P4985": [{"mainsnak": {"datavalue": {"value": "77"}}, "rank": "normal"}]}},
            "Q4": {"id": "Q4", "missing": true}}})
        .to_string();
        let found = entities("Q1|Q2|Q4", body.as_bytes()).unwrap();
        assert_eq!(found.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 4]);
        assert_eq!(found[1].name.as_deref(), Some("Three"));
        assert_eq!(found[1].tmdb_person, Some(77));
        assert_eq!(found[2].name, None);
        assert!(entities("Q1|Q9", body.as_bytes()).is_err());
        assert!(entities("Q1", b"<html>").is_err());
    }
}
