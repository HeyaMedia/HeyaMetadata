//! Combine bounded owner reports without loading a second copy of the
//! catalog. An album can also appear under an artist. Count its details and
//! providers once, while keeping gaps and references for each owner.
use super::{Domain, REPORT};
use crate::archive::catalog;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

const OWNERS: &str = "SELECT id FROM entity e WHERE NOT retired AND redirect IS NULL
    AND ($1::uuid IS NULL OR id>$1)
    AND kind IN ('movie','tv','anime','artist','release_group','release')
    AND ($2::text IS NULL OR $2=CASE WHEN kind IN ('artist','release_group','release')
        THEN 'music' ELSE kind END)
    AND EXISTS(SELECT FROM projection WHERE entity_id=e.id)
    ORDER BY id LIMIT 64";

// Follow the kinds used by scope.sql. The report still validates each
// relation and provider claim. Do not fetch a show's entire cast graph.
const FAMILY: &str = "WITH RECURSIVE tree(id,kind) AS (
    SELECT id,kind FROM entity WHERE id=ANY($1)
    UNION
    SELECT e.id,e.kind FROM tree t CROSS JOIN LATERAL (
        SELECT target AS id FROM dependency WHERE source=t.id
        UNION ALL SELECT source FROM dependency WHERE target=t.id AND t.kind IN ('artist','release_group')
    ) d JOIN entity e ON e.id=d.id AND NOT e.retired AND e.redirect IS NULL
    WHERE (t.kind,e.kind) IN (
        ('tv','season'),('tv','episode'),('season','episode'),('anime','anime_season'),
        ('anime','anime_episode'),('anime_season','anime_episode'),('artist','release_group'),
        ('artist','release'),('release_group','release'),('release','recording'))
) SELECT id,EXISTS(SELECT FROM projection WHERE entity_id=tree.id) AS published FROM tree";

pub(super) async fn all(
    pool: &PgPool,
    lang: &str,
    domain: Option<Domain>,
    limit: i64,
    offset: i64,
) -> Result<Value> {
    let domain = domain.map(Domain::name);
    let mut total = json!({"language":lang,"domain":domain,"id":null,"limit":limit,"offset":offset,"owner_exists":true});
    let mut groups = Groups::default();
    let mut seen = HashSet::new();
    let mut after = None::<Uuid>;
    loop {
        let mut owners: Vec<Uuid> = sqlx::query_scalar(OWNERS)
            .bind(after)
            .bind(domain)
            .fetch_all(pool)
            .await?;
        if owners.is_empty() {
            break;
        }
        let (ids, duplicates) = loop {
            let family: Vec<(Uuid, bool)> =
                sqlx::query_as(FAMILY).bind(&owners).fetch_all(pool).await?;
            let ids: Vec<_> = family
                .iter()
                .filter_map(|(id, published)| published.then_some(*id))
                .collect();
            if ids.len() <= 4000 {
                let duplicates: Vec<_> = family
                    .into_iter()
                    .filter_map(|(id, _)| seen.contains(&id).then_some(id))
                    .collect();
                break (ids, duplicates);
            }
            ensure!(
                owners.len() > 1,
                "catalog relationship scope too large for owner {}",
                owners[0]
            );
            owners.truncate(owners.len() / 2);
        };
        let mut tx = catalog::scope(pool, &ids).await?;
        let (Json(page), members): (Json<Value>, Vec<Uuid>) = sqlx::query_as(REPORT)
            .bind(lang)
            .bind(domain)
            .bind(None::<Uuid>)
            .bind(&owners)
            .bind(offset + limit)
            .bind(0_i64)
            .bind(duplicates)
            .fetch_one(&mut *tx)
            .await?;
        seen.extend(members);
        groups.merge(page, limit, offset);
        after = owners.last().copied();
    }
    for (name, rows) in groups.0 {
        total[name] = Value::Array(rows.into_values().collect());
    }
    for name in ["entities", "providers", "screen_references", "gaps"] {
        if total[name].is_null() {
            total[name] = json!([]);
        }
    }
    Ok(total)
}

type Rows = BTreeMap<Vec<(bool, String)>, Value>;
#[derive(Default)]
struct Groups(BTreeMap<&'static str, Rows>);

impl Groups {
    fn merge(&mut self, mut page: Value, limit: i64, offset: i64) {
        for (name, keys) in [
            ("entities", &["domain", "kind"][..]),
            ("providers", &["domain", "provider"]),
            (
                "screen_references",
                &["domain", "relation", "kind", "scheme", "parent_scheme"],
            ),
            ("gaps", &["domain", "gap"]),
        ] {
            let groups = self.0.entry(name).or_default();
            for mut row in page[name].as_array_mut().unwrap().drain(..) {
                let key = keys
                    .iter()
                    .map(|k| (row[k].is_null(), row[k].as_str().unwrap_or_default().into()))
                    .collect();
                let result = groups.entry(key).or_insert_with(|| json!({}));
                if name == "gaps" {
                    // SQL orders gaps by owner first, so each page resumes
                    // exactly where the previous page ended for this group.
                    let before = result["total"].as_i64().unwrap_or_default();
                    let count = before + row["total"].as_i64().unwrap();
                    let mut items = result["items"]
                        .take()
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    items.extend(
                        row["items"]
                            .as_array_mut()
                            .unwrap()
                            .drain(..)
                            .skip((offset - before).max(0) as usize)
                            .take(limit as usize - items.len()),
                    );
                    *result = json!({"domain":row["domain"],"gap":row["gap"],"items":items,
                        "total":count,"next_offset":(count>limit+offset).then_some(limit+offset)});
                } else {
                    for (field, val) in row.as_object().unwrap() {
                        result[field] = match val.as_i64() {
                            Some(n) => Value::from(n + result[field].as_i64().unwrap_or_default()),
                            None => val.clone(),
                        };
                    }
                }
            }
        }
    }
}
