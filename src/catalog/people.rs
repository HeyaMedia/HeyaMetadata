//! One person that two sources know is one record. TVmaze gives a person no ID
//! of another source, so only proof joins it to the TMDB person: the same title
//! with the same name in both casts, once in each. A name alone never does, and
//! a birthday that differs rules it out. The TMDB record is the one kept.
//!
//! The hourly run reads the titles whose casts were saved since the last one,
//! and once a week all TVmaze people.

use super::model::Link;
use crate::items;
use anyhow::Result;
use sqlx::{PgPool, Postgres, Transaction};

/// The name as two casts are compared by.
macro_rules! name {
    ($column:literal) => {
        concat!("regexp_replace(fold(", $column, "),'[^[:alnum:]]','','g')")
    };
}

/// Before a TVmaze cast is saved: give the TVmaze ID of each proven person to
/// the TMDB person of the title, so that the mention finds that record.
pub(crate) async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    title: i32,
    links: &[&Link],
) -> Result<()> {
    let cast: Vec<(&str, &str, Option<&str>)> = links
        .iter()
        .filter(|l| l.relation == "cast" || l.relation == "guest_stars")
        .filter_map(|l| {
            let target = l.target.as_ref().filter(|t| t.scheme == "tvmaze")?;
            Some((target.value.as_str(), l.title.as_str(), l.date.as_deref()))
        })
        .collect();
    if cast.is_empty() {
        return Ok(());
    }
    sqlx::query(concat!(
        "WITH said AS (
           SELECT value,",
        name!("title"),
        " AS name,born FROM unnest($2::text[],$3::text[],$4::text[]) u(value,title,born)
         ), once AS (
           SELECT name,min(value) AS value,min(born) AS born FROM said
           WHERE name<>'' GROUP BY name HAVING count(DISTINCT value)=1
         ), there AS (
           SELECT ",
        name!("p.title"),
        " AS name,min(c.person_id) AS person FROM credits c
           JOIN terms j ON j.id=c.job_id AND j.code='actor' JOIN items p ON p.id=c.person_id
           WHERE c.item_id=$1 AND c.provider='tmdb' GROUP BY 1 HAVING count(DISTINCT c.person_id)=1
         )
         INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT there.person,'person','tvmaze',once.value FROM once
         JOIN there USING (name) JOIN items p ON p.id=there.person
         WHERE (once.born IS NULL OR p.date IS NULL OR p.date::text=once.born)
           AND NOT EXISTS (SELECT FROM external_ids x
               WHERE x.item_id=there.person AND x.provider='tvmaze')
         ON CONFLICT DO NOTHING"
    ))
    .bind(title)
    .bind(cast.iter().map(|c| c.0).collect::<Vec<_>>())
    .bind(cast.iter().map(|c| c.1).collect::<Vec<_>>())
    .bind(cast.iter().map(|c| c.2).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Note titles whose casts changed, for the next run of [`join`].
pub(crate) async fn due(tx: &mut Transaction<'_, Postgres>, titles: &[i32]) -> Result<()> {
    sqlx::query(
        "INSERT INTO people_join_due(title_id)
         SELECT DISTINCT title FROM unnest($1::int[]) t(title) ORDER BY title
         ON CONFLICT DO NOTHING",
    )
    .bind(titles)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Join the records that only TVmaze knows to their TMDB person, where the
/// proof holds. It can run again at any time: it covers a TVmaze cast that was
/// saved before the TMDB one. One run takes as many as fit its task.
pub(crate) async fn join(pool: &PgPool) -> Result<u64> {
    let all: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM people_join_read
             WHERE read_at>now()-interval '7 days')",
    )
    .fetch_one(pool)
    .await?;
    // Taken before they are read: a cast that is saved meanwhile is noted anew.
    let titles: Vec<i32> = sqlx::query_scalar("DELETE FROM people_join_due RETURNING title_id")
        .fetch_all(pool)
        .await?;
    if !all && titles.is_empty() {
        return Ok(0);
    }
    let joined = found(pool, (!all).then_some(&titles[..])).await;
    let joined = match joined {
        Ok(joined) => joined,
        Err(error) => {
            let mut tx = pool.begin().await?;
            due(&mut tx, &titles).await?;
            tx.commit().await?;
            return Err(error);
        }
    };
    if all {
        sqlx::query(
            "INSERT INTO people_join_read(read_at) VALUES(now())
             ON CONFLICT(one) DO UPDATE SET read_at=excluded.read_at",
        )
        .execute(pool)
        .await?;
    }
    Ok(joined)
}

/// The people whom only TVmaze knows: all of them, or those in these titles.
macro_rules! lone {
    ($from:literal) => {
        concat!(
            "WITH lone AS MATERIALIZED (
               SELECT x.item_id AS id FROM ",
            $from,
            " WHERE x.kind='person' AND x.provider='tvmaze' AND NOT EXISTS (
                   SELECT FROM external_ids y
                   WHERE y.item_id=x.item_id AND y.provider<>'tvmaze')
             )"
        )
    };
}

/// The pairs that the casts prove, joined.
async fn found(pool: &PgPool, titles: Option<&[i32]>) -> Result<u64> {
    const AT_MOST: i64 = 10_000;
    const GROUP: usize = 100;
    macro_rules! proven {
        ($from:literal) => {
            concat!(
                lone!($from),
                ", here AS MATERIALIZED (
                   SELECT DISTINCT c.item_id AS title,c.person_id,fold(p.title) AS name FROM lone
                   JOIN credits c ON c.person_id=lone.id AND c.provider='tvmaze'
                   JOIN terms j ON j.id=c.job_id AND j.code='actor' JOIN items p ON p.id=c.person_id
                 ), said AS (
                   SELECT title,name,min(person_id) AS old FROM here WHERE name<>''
                   GROUP BY title,name HAVING count(DISTINCT person_id)=1
                 ), proven AS (
                   SELECT s.old,min(t.id) AS new FROM said s
                   JOIN items t ON t.kind='person' AND fold(t.title)=s.name
                   WHERE EXISTS (SELECT FROM credits c JOIN terms j ON j.id=c.job_id AND j.code='actor'
                       WHERE c.item_id=s.title AND c.person_id=t.id AND c.provider='tmdb')
                   GROUP BY s.title,s.old HAVING count(*)=1
                 ), single AS (
                   SELECT old,min(new) AS new FROM proven GROUP BY old HAVING count(DISTINCT new)=1
                 ), fair AS (
                   SELECT old,new,count(*) OVER (PARTITION BY new) AS claims FROM single
                 )
                 SELECT f.old,f.new FROM fair f JOIN items a ON a.id=f.old JOIN items b ON b.id=f.new
                 WHERE f.claims=1 AND (a.date IS NULL OR b.date IS NULL OR a.date=b.date)
                   AND NOT EXISTS (SELECT FROM external_ids x
                       WHERE x.item_id=f.new AND x.provider='tvmaze')
                   -- Nobody else of the name may be in a cast of theirs: a run
                   -- over some titles does not see the whole claim.
                   AND NOT EXISTS (SELECT FROM items o
                       JOIN external_ids t ON t.item_id=o.id AND t.kind='person' AND t.provider='tvmaze'
                       WHERE o.kind='person' AND fold(o.title)=fold(b.title) AND o.id<>f.old
                         AND NOT EXISTS (SELECT FROM external_ids y
                             WHERE y.item_id=o.id AND y.provider<>'tvmaze')
                         AND EXISTS (SELECT FROM credits c JOIN credits m ON m.item_id=c.item_id
                             AND m.person_id=f.new AND m.provider='tmdb'
                             WHERE c.person_id=o.id AND c.provider='tvmaze'))
                 ORDER BY f.old LIMIT $1"
            )
        };
    }
    // Names are compared as the index folds them, which drops accents and
    // punctuation, so each is looked up instead of folding every cast.
    let pairs: Vec<(i32, i32)> = match titles {
        None => {
            sqlx::query_as(proven!("external_ids x"))
                .bind(AT_MOST)
                .fetch_all(pool)
                .await?
        }
        Some(titles) => {
            sqlx::query_as(proven!(
                "(SELECT DISTINCT c.person_id FROM unnest($2::int[]) d(id)
                    JOIN credits c ON c.item_id=d.id AND c.provider='tvmaze') d
                  JOIN external_ids x ON x.item_id=d.person_id"
            ))
            .bind(AT_MOST)
            .bind(titles)
            .fetch_all(pool)
            .await?
        }
    };
    let started = std::time::Instant::now();
    let mut joined = 0;
    for group in pairs.chunks(GROUP) {
        let mut tx = pool.begin().await?;
        joined += merge_group(&mut tx, group).await?;
        tx.commit().await?;
    }
    if joined > 0 {
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(joined, ms, "joined TVmaze people to their TMDB records");
    }
    Ok(joined)
}

/// Merge a group of people at once. A person whom only TVmaze knows has rows in
/// `people`, `external_ids` and `credits`; a pair with anything else goes through
/// [`items::merge`] by itself, which knows every table. Sent one statement per
/// table and person, the same work takes seconds for each.
async fn merge_group(tx: &mut Transaction<'_, Postgres>, pairs: &[(i32, i32)]) -> Result<u64> {
    let olds: Vec<i32> = pairs.iter().map(|pair| pair.0).collect();
    let news: Vec<i32> = pairs.iter().map(|pair| pair.1).collect();
    sqlx::query("SELECT id FROM items WHERE id=ANY($1) OR id=ANY($2) ORDER BY id FOR UPDATE")
        .bind(&olds)
        .bind(&news)
        .execute(&mut **tx)
        .await?;
    // Pairs whose records are still people, split by what the old one has.
    let found: Vec<(i32, i32, bool)> = sqlx::query_as(
        "SELECT p.old,p.new,EXISTS(SELECT FROM titles x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM descriptions x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM ratings x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM artwork x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM item_genres x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM videos x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM websites x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM relations x WHERE x.item_id=p.old OR x.other_id=p.old)
             OR EXISTS(SELECT FROM links x WHERE x.from_id=p.old OR x.to_id=p.old)
             OR EXISTS(SELECT FROM sources x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM lookups x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM lookup_candidates x WHERE x.item_id=p.old)
             OR EXISTS(SELECT FROM match_decisions x WHERE x.item_id=p.old OR x.other_id=p.old)
         FROM unnest($1::int[],$2::int[]) p(old,new)
         JOIN items a ON a.id=p.old AND a.kind='person'
         JOIN items b ON b.id=p.new AND b.kind='person'",
    )
    .bind(&olds)
    .bind(&news)
    .fetch_all(&mut **tx)
    .await?;
    for &(old, new, _) in found.iter().filter(|pair| pair.2) {
        items::merge(tx, old, new).await?;
    }
    let olds: Vec<i32> = found.iter().filter(|p| !p.2).map(|p| p.0).collect();
    let news: Vec<i32> = found.iter().filter(|p| !p.2).map(|p| p.1).collect();
    for sql in [
        "INSERT INTO people SELECT r.* FROM unnest($1::int[],$2::int[]) p(old,new)
         JOIN people o ON o.item_id=p.old,
             jsonb_populate_record(NULL::people,
                 to_jsonb(o)||jsonb_build_object('item_id',p.new)) r
         ON CONFLICT DO NOTHING",
        "UPDATE external_ids x SET item_id=p.new
         FROM unnest($1::int[],$2::int[]) p(old,new) WHERE x.item_id=p.old",
        "DELETE FROM credits a USING unnest($1::int[],$2::int[]) p(old,new), credits b
         WHERE a.person_id=p.old AND b.person_id=p.new AND a.item_id=b.item_id
           AND a.job_id=b.job_id AND a.provider=b.provider
           AND a.character IS NOT DISTINCT FROM b.character",
        "UPDATE credits c SET person_id=p.new
         FROM unnest($1::int[],$2::int[]) p(old,new) WHERE c.person_id=p.old",
        "INSERT INTO item_merges(old_uuid,new_uuid)
         SELECT a.uuid,b.uuid FROM unnest($1::int[],$2::int[]) p(old,new)
         JOIN items a ON a.id=p.old JOIN items b ON b.id=p.new
         ON CONFLICT (old_uuid) DO UPDATE SET new_uuid=excluded.new_uuid,merged_at=now()",
        "INSERT INTO pending_change(item_uuid,action,merged_into)
         SELECT a.uuid,'merged',b.uuid FROM unnest($1::int[],$2::int[]) p(old,new)
         JOIN items a ON a.id=p.old JOIN items b ON b.id=p.new",
    ] {
        sqlx::query(sql)
            .bind(&olds)
            .bind(&news)
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM items WHERE id=ANY($1)")
        .bind(&olds)
        .execute(&mut **tx)
        .await?;
    items::changed_many(tx, &news).await?;
    Ok(found.len() as u64)
}
