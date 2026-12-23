//! What each provider answer says, in typed tables. A source is one row of
//! `source_record` or `imported_source`, named by its `source_key`. What is
//! saved is read back as an equal `Facts`, which `merge::combine` takes.
//! MusicBrainz sources are not stored here, since the `mb` tables hold them.

pub(crate) mod check;
mod decode;
mod encode;
mod names;
mod rows;
pub(crate) mod usage;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use self::{
    names::{Keys, Names},
    rows::Rows,
};
use super::{merge::Input, model::Facts};

/// Raise this when the tables or their use change, so that equal facts are
/// written again.
const LAYOUT: u8 = 2;

fn digest(facts: &Facts) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update([LAYOUT]);
    hash.update(serde_json::to_vec(facts)?);
    Ok(format!("\\x{}", hex::encode(hash.finalize())))
}

/// Replace the saved facts of one source. The caller holds its source row, and
/// saves once in a transaction, so that two writers cannot deadlock.
/// Returns false, having written nothing, when the facts are unchanged.
pub(crate) async fn save(conn: &mut PgConnection, source: i32, facts: &Facts) -> Result<bool> {
    Ok(save_all(conn, &[(source, facts)]).await? == 1)
}

/// As `save`, for many sources at once, with one statement for each table.
/// Each source may appear once. Returns how many were written.
pub(crate) async fn save_all(conn: &mut PgConnection, sources: &[(i32, &Facts)]) -> Result<usize> {
    let keys: Vec<i32> = sources.iter().map(|(key, _)| *key).collect();
    let saved: Vec<(i32, String)> = sqlx::query_as(
        "SELECT source,'\\x'||encode(digest,'hex') FROM fact WHERE source = ANY($1)",
    )
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?;
    let saved: BTreeMap<i32, String> = saved.into_iter().collect();
    let mut changed = Vec::new();
    for &(source, facts) in sources {
        let digest = digest(facts)?;
        if saved.get(&source) != Some(&digest) {
            changed.push((source, digest, facts));
        }
    }
    if changed.is_empty() {
        return Ok(0);
    }
    let mut names = Keys::default();
    let mut unused = Rows::default();
    for (source, digest, facts) in &changed {
        encode::encode(&mut unused, &mut names, *source, digest, facts)?;
    }
    names.resolve(conn).await?;
    let mut rows = Rows::default();
    for (source, digest, facts) in &changed {
        encode::encode(&mut rows, &mut names, *source, digest, facts)?;
    }
    // Deleting the `fact` row deletes the rows of every other table.
    sqlx::query("DELETE FROM fact WHERE source = ANY($1)")
        .bind(changed.iter().map(|c| c.0).collect::<Vec<_>>())
        .execute(&mut *conn)
        .await?;
    rows.insert(conn).await?;
    Ok(changed.len())
}

/// The saved sources of these records, in the order that `combine` expects
/// them to be read. A source without saved facts is left out. This takes four
/// statements, however many records are asked for.
// `compose` needs the source keys too and uses `load_sources`.
#[allow(dead_code)]
pub(crate) async fn load(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, Vec<Input>>> {
    let mut records = BTreeMap::<Uuid, Vec<Input>>::new();
    for (entity, _, _, input) in load_sources(conn, ids).await? {
        records.entry(entity).or_default().push(input);
    }
    Ok(records)
}

pub(in crate::catalog) async fn load_sources(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<(Uuid, i32, Option<i64>, Input)>> {
    // The last column is when the source was checked, in microseconds.
    let sources: Vec<(Uuid, i32, String, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT entity_id,source_key,provider,language,external,
             (extract(epoch from checked_at)*1000000)::bigint FROM source_record
         WHERE entity_id = ANY($1) AND document IS NOT NULL AND provider<>'musicbrainz'
         UNION ALL
         SELECT entity_id,source_key,provider,'und',external,NULL FROM imported_source
         WHERE entity_id = ANY($1) AND provider<>'musicbrainz'
         ORDER BY 1,3,4,5",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let keys: Vec<i32> = sources.iter().map(|s| s.1).collect();
    let found: Vec<(String, i32, String)> = sqlx::query_as(AssertSqlSafe(rows::select()))
        .bind(&keys)
        .fetch_all(&mut *conn)
        .await?;
    let mut saved = BTreeMap::<i32, Rows>::new();
    for (table, source, row) in found {
        saved.entry(source).or_default().push(&table, &row)?;
    }
    let mut names = Names::default();
    for rows in saved.values() {
        decode::decode(rows, &mut names)?;
    }
    names.resolve(conn).await?;
    let mut loaded = Vec::with_capacity(saved.len());
    for (entity, key, provider, language, external, checked) in sources {
        let Some(rows) = saved.get(&key) else {
            continue;
        };
        let facts = decode::decode(rows, &mut names)
            .with_context(|| format!("read the facts of source {key}"))?;
        loaded.push((
            entity,
            key,
            checked,
            Input {
                provider,
                language,
                external,
                facts,
            },
        ));
    }
    Ok(loaded)
}
pub(crate) use encode::image_id;
