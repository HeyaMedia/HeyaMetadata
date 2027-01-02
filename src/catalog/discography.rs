//! A read model, never an identity merge. An edition keeps its own UUID,
//! provider, original title, release date and independently ordered tracks.
use super::model::Link;
use heya_metadata_api::GroupingEvidence as Basis;
pub use heya_metadata_api::{Discography, DiscographyItem};
use sqlx::{FromRow, PgConnection, PgPool, types::Json};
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

#[cfg_attr(test, derive(Clone))]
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

/// Releases and release groups of one artist. A store's releases belong to no
/// group until the titles and tracks say so.
const ENTRIES: &str = "
-- Each side gives its first ones, so that the hundreds of thousands of a
-- compiler are not all sorted. A credit can name an artist twice.
WITH entries AS (
  (SELECT al.item_id AS id,'release_group' AS relation,NULL::int AS album_id
   FROM artist_credit_names n JOIN albums al USING(artist_credit_id) WHERE n.artist_id=$1
   ORDER BY al.item_id LIMIT 10000)
  UNION
  (SELECT r.item_id,CASE WHEN r.album_id IS NULL THEN 'store_release' ELSE 'editions' END,
     r.album_id
   FROM artist_credit_names n JOIN releases r USING(artist_credit_id) WHERE n.artist_id=$1
   ORDER BY r.item_id LIMIT 10000)
  ORDER BY 1,2,3 LIMIT 5000
)
SELECT i.uuid,i.title,i.date,e.relation,p.uuid AS parent,r.barcode,
  primary_type.name AS primary_type,secondary.name AS secondary_type,picture.url AS image,
  CASE WHEN mr.item_id IS NOT NULL THEN 'musicbrainz' ELSE (SELECT x.provider
    FROM external_ids x WHERE x.item_id=i.id ORDER BY x.provider LIMIT 1) END AS source,
  ARRAY(SELECT DISTINCT t.title FROM titles t WHERE t.item_id=i.id AND t.title<>i.title
    ORDER BY 1 LIMIT 16) AS aliases,
  EXISTS (SELECT FROM tracks t WHERE t.release_id=i.id) AS tracks,track.sequence,
  CASE decision.action WHEN 'join' THEN decision.bucket WHEN 'separate' THEN i.uuid END
    AS reviewed
FROM entries e
JOIN items i ON i.id=e.id
LEFT JOIN items p ON p.id=e.album_id
LEFT JOIN musicbrainz_records mr ON mr.item_id=i.id
LEFT JOIN releases r ON r.item_id=i.id
LEFT JOIN albums al ON al.item_id=coalesce(e.album_id,i.id)
LEFT JOIN terms primary_type ON primary_type.id=coalesce(al.type_id,r.type_id)
LEFT JOIN terms secondary ON secondary.id=al.other_type_ids[1]
LEFT JOIN artwork picture ON picture.id=i.image_id
LEFT JOIN LATERAL (
  -- Only an album of a store is compared by its tracks.
  SELECT jsonb_agg(jsonb_build_array(s.title,s.length_ms) ORDER BY s.disc,s.position) AS sequence
  FROM (SELECT coalesce(t.title,song.title) AS title,t.length_ms,d.position AS disc,t.position
    FROM tracks t JOIN discs d ON d.id=t.disc_id JOIN items song ON song.id=t.song_id
    WHERE t.release_id=i.id AND EXISTS (SELECT FROM entries WHERE relation='store_release')
    ORDER BY d.position,t.position LIMIT 32) s
) track ON true
LEFT JOIN LATERAL (
  SELECT d.action,album.uuid AS bucket FROM album_decisions d
  LEFT JOIN items album ON album.id=d.album_id
  WHERE d.artist_id=$1 AND d.release_id=i.id ORDER BY d.id DESC LIMIT 1
) decision ON true
ORDER BY i.uuid";

#[derive(FromRow)]
struct Entry {
    uuid: Uuid,
    title: String,
    date: Option<String>,
    relation: String,
    parent: Option<Uuid>,
    barcode: Option<String>,
    primary_type: Option<String>,
    secondary_type: Option<String>,
    image: Option<String>,
    source: Option<String>,
    aliases: Vec<String>,
    tracks: bool,
    sequence: Option<Json<Vec<Track>>>,
    reviewed: Option<Uuid>,
}

async fn entries(conn: &mut PgConnection, artist: i32) -> sqlx::Result<Vec<Row>> {
    let found: Vec<Entry> = sqlx::query_as(ENTRIES).bind(artist).fetch_all(conn).await?;
    Ok(found
        .into_iter()
        .map(|e| Row {
            link: Json(Link {
                entity_id: Some(e.uuid),
                relation: e.relation,
                title: e.title,
                date: e.date,
                source: e.source,
                role: e.secondary_type.or_else(|| e.primary_type.clone()),
                release_type: e.primary_type,
                image: e.image,
                ..Default::default()
            }),
            aliases: (!e.aliases.is_empty()).then_some(Json(e.aliases)),
            parent: e.parent,
            barcode: e.barcode,
            reviewed: e.reviewed,
            tracks: e.tracks,
            sequence: e.sequence,
        })
        .collect())
}

async fn artist(conn: &mut PgConnection, uuid: Uuid) -> sqlx::Result<Option<i32>> {
    sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1 AND kind='artist'")
        .bind(uuid)
        .fetch_optional(conn)
        .await
}

pub async fn read(pool: &PgPool, artist_id: Uuid) -> sqlx::Result<Option<Discography>> {
    let mut conn = pool.acquire().await?;
    let Some(id) = artist(&mut conn, artist_id).await? else {
        return Ok(None);
    };
    Ok(Some(Discography {
        artist_id,
        items: group(entries(&mut conn, id).await?),
    }))
}

/// A manual bucket never moves an ID or schedules a provider request. Validate
/// the entire selection before appending any rows so a stale ID cannot silently
/// change only half a group.
pub async fn review(
    pool: &PgPool,
    artist_id: Uuid,
    members: &[Uuid],
    action: &str,
    actor: &str,
    reason: &str,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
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
    let mut tx = pool.begin().await?;
    let id = artist(&mut tx, artist_id)
        .await?
        .context("unknown artist")?;
    let listed = entries(&mut tx, id).await?;
    let allowed: BTreeSet<_> = listed.iter().filter_map(|r| r.link.entity_id).collect();
    ensure!(
        members.iter().all(|id| allowed.contains(id)),
        "all releases must belong to this artist"
    );
    // A joined group is named after its release group, or its first member.
    let anchor = (action == "join").then(|| {
        listed
            .iter()
            .filter(|r| r.link.relation == "release_group")
            .filter_map(|r| r.link.entity_id)
            .find(|id| members.contains(id))
            .unwrap_or(members[0])
    });
    sqlx::query(
        "INSERT INTO album_decisions(artist_id,release_id,album_id,action,reason)
         SELECT $1,m.id,(SELECT id FROM items WHERE uuid=$3),$4,$5
         FROM items m WHERE m.uuid=ANY($2)",
    )
    .bind(id)
    .bind(members)
    .bind(anchor)
    .bind(action)
    .bind(format!("{}: {}", actor.trim(), reason.trim()))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
