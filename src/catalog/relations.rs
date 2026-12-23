use super::{
    Tx,
    model::{Link, Reference},
};
use anyhow::{Context, Result, ensure};
pub use heya_metadata_api::LinkPage;
use schemars::JsonSchema;
use sqlx::{PgConnection, PgPool, types::Json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Whether a link to this target gets an identity of its own.
pub(super) fn names_identity(r: &Reference) -> bool {
    r.kind != "video"
        && r.kind != "url"
        && r.scheme != "lastfm_url"
        && !matches!(r.scheme.as_str(), "anilist" | "mal")
}

// Bulk allocate minimal identities for typed references. No provider work or
// content publication is implied by a stub. A local detail lookup can fill it.
pub async fn attach(tx: &mut Tx<'_>, id: Uuid, links: &mut [Link]) -> Result<()> {
    let refs: BTreeSet<_> = links
        .iter()
        .filter_map(|l| l.target.as_ref())
        .filter(|r| names_identity(r))
        .collect();
    if refs.is_empty() {
        return Ok(());
    }
    let rows:Vec<(String,String,String,Uuid)>=sqlx::query_as(
        "WITH requested AS MATERIALIZED (
           SELECT r.*,gen_random_uuid() AS proposed FROM jsonb_to_recordset($1)
               AS r(kind text,scheme text,value text)
         ), missing AS MATERIALIZED (
           SELECT r.* FROM requested r WHERE NOT EXISTS (SELECT 1 FROM claim c
             WHERE (c.kind,c.scheme,c.value)=(r.kind,r.scheme,r.value))
         ), entities AS (
           INSERT INTO entity(id,kind) SELECT proposed,kind FROM missing RETURNING id
         ), added AS (
           INSERT INTO claim(kind,scheme,value,entity_id) SELECT kind,scheme,value,id FROM missing
             JOIN entities ON id=proposed RETURNING kind,scheme,value,entity_id
         )
         SELECT * FROM added UNION ALL SELECT c.kind,c.scheme,c.value,c.entity_id
         FROM requested r JOIN claim c USING(kind,scheme,value) JOIN entity e ON c.entity_id=e.id WHERE NOT e.retired")
        .bind(Json(&refs)).fetch_all(&mut **tx).await?;
    let ids: BTreeMap<_, _> = rows
        .into_iter()
        .map(|(kind, scheme, value, id)| {
            (
                Reference {
                    kind,
                    scheme,
                    value,
                },
                id,
            )
        })
        .collect();
    for link in links {
        link.entity_id = link.target.as_ref().and_then(|r| ids.get(r).copied());
    }
    sqlx::query(
        "INSERT INTO dependency(source,target) SELECT $1,unnest($2::uuid[]) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(ids.into_values().collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The identities that these targets have now, without creating any. One
/// statement, however many there are.
pub(super) async fn find(
    conn: &mut PgConnection,
    refs: &BTreeSet<Reference>,
) -> Result<BTreeMap<Reference, Uuid>> {
    let refs: Vec<_> = refs.iter().filter(|r| names_identity(r)).collect();
    let rows: Vec<(String, String, String, Uuid)> = sqlx::query_as(
        "SELECT c.kind,c.scheme,c.value,c.entity_id
         FROM unnest($1::text[],$2::text[],$3::text[]) r(kind,scheme,value)
         JOIN claim c USING(kind,scheme,value) JOIN entity e ON c.entity_id=e.id
         WHERE NOT e.retired",
    )
    .bind(refs.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>())
    .bind(refs.iter().map(|r| r.scheme.as_str()).collect::<Vec<_>>())
    .bind(refs.iter().map(|r| r.value.as_str()).collect::<Vec<_>>())
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, scheme, value, id)| {
            (
                Reference {
                    kind,
                    scheme,
                    value,
                },
                id,
            )
        })
        .collect())
}

/// Name the targets of links, as `attach` does.
pub(super) fn assign(links: &mut [Link], ids: &BTreeMap<Reference, Uuid>) {
    for link in links {
        link.entity_id = link.target.as_ref().and_then(|r| ids.get(r).copied());
    }
}

#[derive(Default, serde::Deserialize, JsonSchema, clap::Args)]
pub struct Filter {
    #[arg(long)]
    pub relation: Option<String>,
    #[arg(long)]
    pub order: Option<String>,
    #[arg(long)]
    pub season: Option<i32>,
    #[arg(long)]
    pub number: Option<String>,
}
pub async fn page(
    pool: &PgPool,
    id: Uuid,
    lang: &str,
    filter: &Filter,
    offset: i64,
    limit: i64,
) -> Result<Option<LinkPage>> {
    ensure!(
        (0..=100_000).contains(&offset) && (1..=100).contains(&limit),
        "invalid page"
    );
    let mut snapshot = crate::archive::catalog::scope(pool, &[id]).await?;
    let row:Option<(i64,Json<Vec<Link>>)>=sqlx::query_as(
        "SELECT revision,coalesce((SELECT jsonb_agg(item ORDER BY n) FROM (
           SELECT item,n FROM jsonb_array_elements(p.links) WITH ORDINALITY AS l(item,n)
           WHERE ($3 IS NULL OR item->>'relation'=$3)
             AND (($6::text IS NULL AND $7::integer IS NULL AND $8::text IS NULL) OR EXISTS (
               SELECT 1 FROM jsonb_array_elements(item->'placements') a
               WHERE ($6 IS NULL OR a->>'scheme'=$6)
                 AND ($7 IS NULL OR (a->>'season')::integer=$7)
                 AND ($8 IS NULL OR a->>'episode'=$8)
             ))
           ORDER BY n OFFSET $4 LIMIT $5
         ) page),'[]'::jsonb)
         FROM projection p JOIN entity e ON e.id=p.entity_id WHERE entity_id=$1 AND NOT e.retired
         ORDER BY (language=$2) DESC,(language='und') DESC,(language='en-US') DESC,language LIMIT 1")
        .bind(id).bind(lang).bind(&filter.relation).bind(offset).bind(limit+1).bind(&filter.order).bind(filter.season).bind(&filter.number).fetch_optional(&mut *snapshot).await?;
    Ok(row.map(|(revision, Json(mut links))| {
        let next = (links.len() > limit as usize).then_some(offset + limit);
        links.truncate(limit as usize);
        LinkPage {
            revision,
            links,
            next,
        }
    }))
}

pub async fn correct(
    pool: &PgPool,
    action: &str,
    id: Uuid,
    target: Option<Uuid>,
    actor: &str,
    reason: &str,
) -> Result<()> {
    ensure!(
        !actor.trim().is_empty() && !reason.trim().is_empty(),
        "actor and reason required"
    );
    ensure!(
        matches!(action, "merge" | "retire" | "reject")
            && (action == "retire") == target.is_none()
            && target != Some(id),
        "invalid correction"
    );
    let mut tx = pool.begin().await?;
    super::lock(&mut tx).await?;
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM entity WHERE id=$1 AND NOT retired AND redirect IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .context("unknown or inactive identity")?;
    let derived:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM claim WHERE (entity_id=$1 OR entity_id=$2) AND scheme='thexem_order')")
        .bind(id).bind(target).fetch_one(&mut *tx).await?;
    ensure!(
        !derived,
        "correct the source numbering on the parent series"
    );
    if let Some(other) = target {
        let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entity WHERE id=$1 AND kind=$2 AND NOT retired AND redirect IS NULL)")
            .bind(other).bind(&kind).fetch_one(&mut *tx).await?;
        ensure!(valid, "target must be active and of the same kind");
    }
    sqlx::query(
        "INSERT INTO identity_decision(action,original,target,actor,reason) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(action)
    .bind(id)
    .bind(target)
    .bind(actor)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    if action == "reject" {
        tx.commit().await?;
        return Ok(());
    }
    // A worker publishes in source -> stream order. Never wait for its source lock here.
    sqlx::query(
        "SELECT generation FROM source_record WHERE entity_id=$1 OR entity_id=$2 FOR UPDATE NOWAIT",
    )
    .bind(id)
    .bind(target)
    .execute(&mut *tx)
    .await?;
    let busy:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM source_record WHERE (entity_id=$1 OR entity_id=$2) AND state IN ('running','queued'))")
        .bind(id).bind(target).fetch_one(&mut *tx).await?;
    ensure!(
        !busy,
        "wait for active fetches before correcting an identity"
    );
    let parents: Vec<Uuid> = sqlx::query_scalar(
        "SELECT source FROM dependency WHERE target=$1 AND source<>$1 ORDER BY source LIMIT 501",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    ensure!(
        parents.len() <= 500,
        "too many dependent records for one correction"
    );
    if let Some(other) = target {
        // The unique constraint refuses conflicting IDs from the same namespace.
        sqlx::query("UPDATE claim SET entity_id=$2 WHERE entity_id=$1")
            .bind(id)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE source_record SET entity_id=$2 WHERE entity_id=$1")
            .bind(id)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE imported_source SET entity_id=$2 WHERE entity_id=$1")
            .bind(id)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        // Keep earlier aliases pointed at the current survivor.
        sqlx::query("UPDATE entity SET redirect=$2 WHERE redirect=$1")
            .bind(id)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        super::rebuild_locked(&mut tx, other).await?;
    }
    if kind == "anime" && target.is_none() {
        let tmdb: Option<String> =
            sqlx::query_scalar("SELECT value FROM claim WHERE entity_id=$1 AND scheme='tmdb'")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(root) = tmdb {
            super::anime::seasons::withdraw(&mut tx, &root, &BTreeSet::new()).await?;
        }
    }
    sqlx::query("UPDATE entity SET retired=true,redirect=$2 WHERE id=$1")
        .bind(id)
        .bind(target)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM dependency WHERE source=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let removed: Vec<(String, i64)> =
        sqlx::query_as("DELETE FROM projection WHERE entity_id=$1 RETURNING language,revision")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    if removed.is_empty() {
        super::change(
            &mut tx,
            id,
            "und",
            1,
            if target.is_some() {
                "redirect"
            } else {
                "delete"
            },
            target,
        )
        .await?;
    }
    for (lang, rev) in removed {
        super::change(
            &mut tx,
            id,
            &lang,
            rev + 1,
            if target.is_some() {
                "redirect"
            } else {
                "delete"
            },
            target,
        )
        .await?;
    }
    for parent in parents {
        if Some(parent) != target {
            super::rebuild_locked(&mut tx, parent).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
