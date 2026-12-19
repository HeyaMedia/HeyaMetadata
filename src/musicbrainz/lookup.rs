//! Optional local evidence for the existing provider pipeline. A miss or
//! unsupported source key falls back to the normal, rate-limited request.
use super::{
    columnar::{self, Mirror},
    store,
};
use crate::{catalog::music, movies::SourceKey};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) async fn local(pool: &PgPool, key: &SourceKey) -> Result<Option<Value>> {
    let Some((kind, _)) = music::endpoint(&key.kind) else {
        return Ok(None);
    };
    let page = music::group_address(key);
    let Ok(id) = Uuid::parse_str(page.as_ref().map_or(&key.external, |p| &p.0)) else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await?;
    let Some(state) = store::checkpoint(&mut conn).await? else {
        return Ok(None);
    };
    let has = |name: &str| state.kinds.iter().any(|k| k == name);
    let mirror = if columnar::enabled(&mut conn).await? {
        Some(Mirror::open(&mut conn).await?)
    } else {
        None
    };
    drop(conn);
    let mut doc = if page.is_some() {
        Value::Null
    } else {
        if !has(kind) {
            return Ok(None);
        }
        let found = match &mirror {
            Some(m) => m.get(kind, id).await?,
            None => {
                sqlx::query_scalar("SELECT body FROM mb_index.document WHERE kind=$1 AND mbid=$2")
                    .bind(kind)
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
            }
        };
        let Some(doc) = found else { return Ok(None) };
        doc
    };
    let groups = kind == "artist";
    if (groups && has("release-group")) || (kind == "release-group" && has("release")) {
        let linked:Vec<Value>=match &mirror{
            Some(m)=>m.list(id,groups).await?,
            None if groups=>sqlx::query_scalar("SELECT jsonb_build_object('id',mbid,'title',body->'title','artist-credit',body->'artist-credit',
                'primary-type',body->'primary-type','secondary-types',body->'secondary-types','first-release-date',body->'first-release-date')
                FROM mb_index.document WHERE kind='release-group' AND (body->'artist-credit') @> $1
                ORDER BY nullif(body->>'first-release-date','') DESC NULLS LAST,mbid")
                .bind(json!([{"artist":{"id":id}}])).fetch_all(pool).await?,
            None=>sqlx::query_scalar("SELECT jsonb_build_object('id',mbid,'title',body->'title','date',body->'date','country',body->'country')
                FROM mb_index.document WHERE kind='release' AND body#>>'{release-group,id}'=$1
                ORDER BY nullif(body->>'date','') DESC NULLS LAST,mbid")
                .bind(id.to_string()).fetch_all(pool).await?,
        };
        if let Some((_, offset)) = page {
            let count = linked.len();
            if count == 0 || offset as usize >= count {
                return Ok(None);
            }
            let items: Vec<_> = linked.into_iter().skip(offset as usize).take(100).collect();
            return Ok(Some(
                json!({"release-group-count":count,"release-group-offset":offset,"release-groups":items}),
            ));
        }
        if !linked.is_empty() {
            doc[if groups { "release-groups" } else { "releases" }] =
                Value::Array(linked.into_iter().take(100).collect());
        }
    }
    Ok((!doc.is_null()).then_some(doc))
}

// Process one keyset page. A co-occurring name is never evidence. Only a
// unique URL in the artist dump can connect independent storefront claims.
pub(crate) async fn link_artists(
    pool: &PgPool,
    artist: Option<Uuid>,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Value> {
    let mut conn = pool.acquire().await?;
    let Some(state) = store::checkpoint(&mut conn).await? else {
        return Ok(json!({"checked":0,"reason":"no_mirror"}));
    };
    anyhow::ensure!(
        state.kinds.iter().any(|k| k == "artist"),
        "import artists first"
    );
    let rows:Vec<(Uuid,String)>=sqlx::query_as(
        "SELECT c.entity_id,c.value FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired
         WHERE c.kind='artist' AND c.scheme='musicbrainz' AND ($1::uuid IS NULL OR c.entity_id>$1)
           AND EXISTS(SELECT FROM dependency d WHERE d.target=c.entity_id AND ($2::uuid IS NULL OR d.source=$2))
         ORDER BY c.entity_id LIMIT $3")
        .bind(after).bind(artist).bind(limit+1).fetch_all(&mut *conn).await?;
    let ids: Vec<Uuid> = rows
        .iter()
        .take(limit as usize)
        .filter_map(|(_, s)| Uuid::parse_str(s).ok())
        .collect();
    let mut docs = Vec::new();
    if columnar::enabled(&mut conn).await? {
        let mirror = Mirror::open(&mut conn).await?;
        for chunk in ids.chunks(32) {
            docs.extend(mirror.artists(chunk).await?);
        }
    } else {
        docs = sqlx::query_scalar(
            "SELECT body FROM mb_index.document WHERE kind='artist' AND mbid=ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
    }
    drop(conn);
    let mut connected = 0;
    for doc in &docs {
        let Some(id) = doc["id"].as_str() else {
            continue;
        };
        if !ids.iter().any(|u| u.to_string() == id) {
            continue;
        }
        let key = SourceKey::new("musicbrainz", "artist", id, "und");
        let Some(facts) = music::normalize(&key, doc) else {
            continue;
        };
        if facts.ids.len() < 2 {
            continue;
        }
        let mut tx = pool.begin().await?;
        crate::catalog::lock(&mut tx).await?;
        let count = async |tx: &mut crate::catalog::Tx<'_>| {
            sqlx::query_scalar::<_,i64>(
            "SELECT count(DISTINCT entity_id) FROM claim c JOIN jsonb_each_text($1) v ON c.scheme=v.key AND c.value=v.value
             WHERE c.kind='artist'")
             .bind(sqlx::types::Json(&facts.ids)).fetch_one(&mut **tx).await
        };
        let before = count(&mut tx).await?;
        if before > 1 {
            crate::catalog::join_references(&mut tx, &key, &facts.ids).await?;
            connected += before - count(&mut tx).await?;
        }
        tx.commit().await?;
    }
    let next = if rows.len() > limit as usize {
        Some(rows[limit as usize - 1].0)
    } else {
        None
    };
    Ok(json!({"checked":ids.len(),"available":docs.len(),"joined":connected,"next":next}))
}
