//! One person that two sources know is one record. TVmaze gives a person no ID
//! of another source, so only proof joins it to the TMDB person: the same title
//! with the same name in both casts, once in each. A name alone never does, and
//! a birthday that differs rules it out. The TMDB record is the one kept.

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

/// Join the records that only TVmaze knows to their TMDB person, where the
/// proof holds. It can run again at any time: it covers a TVmaze cast that was
/// saved before the TMDB one. One run takes as many as fit its task.
pub(crate) async fn join(pool: &PgPool) -> Result<u64> {
    const AT_MOST: i64 = 50;
    let pairs: Vec<(i32, i32)> = sqlx::query_as(concat!(
        // Names are compared as the index folds them, which drops accents and
        // punctuation, so each is looked up instead of folding every cast.
        "WITH lone AS MATERIALIZED (
           SELECT x.item_id AS id FROM external_ids x
           WHERE x.kind='person' AND x.provider='tvmaze' AND NOT EXISTS (SELECT FROM external_ids y
               WHERE y.item_id=x.item_id AND y.provider<>'tvmaze')
         ), here AS MATERIALIZED (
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
         ORDER BY f.old LIMIT $1"
    ))
    .bind(AT_MOST)
    .fetch_all(pool)
    .await?;
    let mut joined = 0;
    for (old, new) in pairs {
        let mut tx = pool.begin().await?;
        items::merge(&mut tx, old, new).await?;
        tx.commit().await?;
        joined += 1;
    }
    if joined > 0 {
        tracing::info!(joined, "joined TVmaze people to their TMDB records");
    }
    Ok(joined)
}
