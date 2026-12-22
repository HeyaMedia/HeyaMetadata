//! A read model, never an identity merge. An edition keeps its own UUID,
//! provider, original title, release date and independently ordered tracks.
use super::model::Link;
use heya_metadata_api::GroupingEvidence as Basis;
pub use heya_metadata_api::{Discography, DiscographyItem};
use sqlx::{PgPool, types::Json};
use std::collections::BTreeSet;
mod matching;
#[cfg(test)]
mod tests;
mod titles;
use matching::group;
pub(crate) use matching::track_name;
pub use titles::eastern;
pub(crate) use titles::{key as title_key, variant};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Row {
    link: Json<Link>,
    aliases: Option<Json<Vec<String>>>,
    parent: Option<Uuid>,
    barcode: Option<String>,
    reviewed: Option<Uuid>,
    tracks: bool,
    sequence: Option<Json<Vec<Track>>>,
}

type Track = (String, Option<i64>);

pub async fn read(pool: &PgPool, artist_id: Uuid) -> sqlx::Result<Option<Discography>> {
    let artist: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entity e WHERE id=$1 AND kind='artist'
        AND NOT retired AND (EXISTS(SELECT FROM projection WHERE entity_id=e.id)
        OR EXISTS(SELECT FROM dependency WHERE target=e.id)))",
    )
    .bind(artist_id)
    .fetch_one(pool)
    .await?;
    if !artist {
        return Ok(None);
    }
    let mut snapshot = crate::archive::catalog::direct_scope(pool, artist_id).await?;
    let rows = sqlx::query_as::<_, Row>(include_str!("discography.sql"))
        .bind(artist_id)
        .fetch_all(&mut *snapshot)
        .await?;
    Ok(Some(Discography {
        artist_id,
        items: group(rows),
    }))
}

/// A manual bucket never moves a claim or schedules a provider request.
/// Serialize reviews for this artist. Validate the entire selection before
/// appending any rows so a stale ID cannot silently change only half a group.
pub async fn review(
    pool: &PgPool,
    artist: Uuid,
    members: &[Uuid],
    action: &str,
    actor: &str,
    reason: &str,
) -> anyhow::Result<()> {
    use anyhow::ensure;
    ensure!(
        matches!(action, "join" | "separate" | "reset"),
        "invalid review action"
    );
    ensure!(
        (1..=100).contains(&members.len())
            && (action != "join" || members.len() >= 2)
            && members.iter().collect::<BTreeSet<_>>().len() == members.len(),
        "select distinct members, at least two for a join"
    );
    ensure!(
        (1..=100).contains(&actor.trim().chars().count())
            && (1..=500).contains(&reason.trim().chars().count()),
        "provide actor and reason"
    );
    let mut tx = crate::archive::catalog::direct_scope(pool, artist).await?;
    sqlx::query("SELECT id FROM entity WHERE id=$1 AND kind='artist' AND NOT retired FOR UPDATE")
        .bind(artist)
        .fetch_one(&mut *tx)
        .await?;
    let allowed: BTreeSet<_> = sqlx::query_as::<_, Row>(include_str!("discography.sql"))
        .bind(artist)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .filter_map(|r| r.link.entity_id)
        .collect();
    ensure!(
        members.iter().all(|id| allowed.contains(id)),
        "all releases must belong to this artist"
    );
    sqlx::query("INSERT INTO discography_decision(artist,member,bucket,action,actor,reason)
          SELECT $1,id,CASE $3::text WHEN 'join' THEN $4::uuid WHEN 'separate' THEN gen_random_uuid() END,$3,$5,$6 FROM unnest($2::uuid[]) AS v(id)")
        .bind(artist).bind(members).bind(action).bind(Uuid::new_v4()).bind(actor.trim()).bind(reason.trim())
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}
