//! What a source says, in the tables that every provider writes to. It shows at
//! once, so only a source whose terms allow it gets here. It fills gaps: what
//! others say of a record stays in front.

use anyhow::{Result, ensure};
use sqlx::{PgPool, Postgres, Transaction};

use super::Record;
use crate::{catalog::save, items};

/// Pictures of a source stand behind those of the others.
const PLACE: i32 = 100;

pub(super) async fn allowed(tx: &mut Transaction<'_, Postgres>, provider: &str) -> Result<bool> {
    let public: Option<bool> =
        sqlx::query_scalar("SELECT public FROM source_rules WHERE provider=$1")
            .bind(provider)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(public == Some(true))
}

pub(super) async fn allow(pool: &PgPool, provider: &str) -> Result<()> {
    // Nobody has read its terms yet, see docs/providers.md.
    ensure!(provider != "genius", "the terms of Genius are not read yet");
    let done = sqlx::query("UPDATE source_rules SET public=true WHERE provider=$1")
        .bind(provider)
        .execute(pool)
        .await?;
    ensure!(done.rows_affected() == 1, "{provider} is not set up yet");
    Ok(())
}

/// The kind of a picture in the words of the artwork table, and whether it is
/// only wanted where nobody else has one. The others are cuts of their own.
fn kind(section: &str, kind: &str) -> Option<(&'static str, bool)> {
    Some(match (section, kind) {
        ("artist", "thumb") => ("artistthumb", true),
        ("artist", "logo") => ("musiclogo", true),
        ("artist", "banner") => ("musicbanner", true),
        ("artist", "background") => ("artistbackground", false),
        ("artist", "wide") => ("wide", false),
        ("artist", "clearart") => ("clearart", false),
        ("artist", "cutout") => ("cutout", false),
        ("album", "cover") => ("cover", true),
        ("album", "back") => ("back", true),
        ("album", "spine") => ("spine", true),
        ("album", "disc") => ("cdart", true),
        ("album", "case_3d") => ("case_3d", false),
        _ => return None,
    })
}

/// The kinds under which others keep the same thing.
fn alike(kind: &str) -> &'static [&'static str] {
    match kind {
        "artistthumb" => &["artistthumb", "profile", "poster"],
        "musiclogo" => &["musiclogo", "hdmusiclogo", "logo"],
        "musicbanner" => &["musicbanner"],
        "cover" => &["cover", "front"],
        "back" => &["back"],
        "cdart" => &["cdart"],
        _ => &[],
    }
}

/// Write the difference to what it said before, and tell those who follow.
pub(super) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    item: i32,
    provider: &str,
    record: &Record,
) -> Result<()> {
    let section: String = sqlx::query_scalar("SELECT kind::text FROM items WHERE id=$1")
        .bind(item)
        .fetch_one(&mut **tx)
        .await?;
    let mut changed = texts(tx, item, provider, record).await?;
    changed += pictures(tx, item, provider, &section, record).await?;
    changed += tags(tx, item, provider, record).await?;
    // Its own ID, which gives the page its link to the source.
    changed += sqlx::query(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT id,kind,$2,$3 FROM items WHERE id=$1 ON CONFLICT DO NOTHING",
    )
    .bind(item)
    .bind(provider)
    .bind(&record.external_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if changed > 0 {
        save::choose(tx, &[item]).await?;
        items::changed(tx, item).await?;
    }
    Ok(())
}

async fn texts(
    tx: &mut Transaction<'_, Postgres>,
    item: i32,
    provider: &str,
    record: &Record,
) -> Result<u64> {
    let texts: Vec<_> = record
        .texts
        .iter()
        .filter(|t| matches!(t.kind, "biography" | "overview"))
        .collect();
    let known = save::languages(tx, texts.iter().filter_map(|t| t.language)).await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::int2[],$4::text[],$5::text[]) w(language_id,type,text)
         ), del AS (
           DELETE FROM descriptions d WHERE d.item_id=$1 AND d.provider=$2
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=d.type
               AND w.language_id IS NOT DISTINCT FROM d.language_id) RETURNING 1
         ), up AS (
           INSERT INTO descriptions(item_id,language_id,provider,type,text)
           SELECT $1,language_id,$2,type,text FROM want
           ON CONFLICT (item_id,provider,type,language_id) DO UPDATE SET text=excluded.text
             WHERE descriptions.text<>excluded.text RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item)
    .bind(provider)
    .bind(
        texts
            .iter()
            .map(|t| t.language.and_then(|l| known.get(l).copied()))
            .collect::<Vec<_>>(),
    )
    .bind(texts.iter().map(|t| t.kind).collect::<Vec<_>>())
    .bind(texts.iter().map(|t| &t.text).collect::<Vec<_>>())
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

async fn pictures(
    tx: &mut Transaction<'_, Postgres>,
    item: i32,
    provider: &str,
    section: &str,
    record: &Record,
) -> Result<u64> {
    let there: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT type FROM artwork WHERE item_id=$1 AND provider<>$2")
            .bind(item)
            .bind(provider)
            .fetch_all(&mut **tx)
            .await?;
    let has = |kind: &str| alike(kind).iter().any(|k| there.iter().any(|t| t == k));
    let wanted: Vec<(&str, &str)> = record
        .pictures
        .iter()
        .filter_map(|p| Some((kind(section, p.kind)?, p.url.as_str())))
        .filter(|((kind, gap), _)| !gap || !has(kind))
        .map(|((kind, _), url)| (kind, url))
        .collect();
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::text[],$4::text[]) WITH ORDINALITY w(type,url,n)
         ), del AS (
           DELETE FROM artwork a WHERE a.item_id=$1 AND a.provider=$2
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=a.type AND w.url=a.url) RETURNING 1
         ), ins AS (
           INSERT INTO artwork(item_id,provider,type,url,position)
           SELECT $1,$2,type,url,$5+n FROM want ON CONFLICT DO NOTHING RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item)
    .bind(provider)
    .bind(wanted.iter().map(|w| w.0).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.1).collect::<Vec<_>>())
    .bind(PLACE)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Its moods. Its genres are coarse, such as `Rock/Pop`, so they only stand
/// where nobody else names one.
async fn tags(
    tx: &mut Transaction<'_, Postgres>,
    item: i32,
    provider: &str,
    record: &Record,
) -> Result<u64> {
    let named: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM item_genres i JOIN genres g ON g.id=i.genre_id
         WHERE i.item_id=$1 AND i.provider<>$2 AND g.type='genre')",
    )
    .bind(item)
    .bind(provider)
    .fetch_one(&mut **tx)
    .await?;
    let (types, names): (Vec<&str>, Vec<&str>) = record
        .tags
        .iter()
        .filter(|(kind, _)| *kind == "mood" || *kind == "genre" && !named)
        .map(|(kind, name)| (*kind, name.as_str()))
        .unzip();
    save::new_genres(&mut **tx, &types, &names).await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT coalesce(a.genre_id,g.id) AS genre_id,min(w.n) AS n
           FROM unnest($3::text[],$4::text[]) WITH ORDINALITY w(t,name,n)
           LEFT JOIN genre_names a ON a.type=w.t AND a.name=w.name
           LEFT JOIN genres g ON g.type=w.t AND g.name=w.name AND g.note IS NULL
           WHERE coalesce(a.genre_id,g.id) IS NOT NULL GROUP BY 1
         ), del AS (
           DELETE FROM item_genres i WHERE i.item_id=$1 AND i.provider=$2
             AND i.genre_id NOT IN (SELECT genre_id FROM want) RETURNING 1
         ), ins AS (
           INSERT INTO item_genres(item_id,genre_id,provider,position)
           SELECT $1,genre_id,$2,n FROM want ON CONFLICT DO NOTHING RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item)
    .bind(provider)
    .bind(&types)
    .bind(&names)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Take what a source says off these records.
pub(super) async fn take(
    tx: &mut Transaction<'_, Postgres>,
    provider: &str,
    ids: &[i32],
) -> Result<()> {
    let mut gone = 0;
    for table in ["descriptions", "artwork", "item_genres", "external_ids"] {
        gone += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE provider=$1 AND item_id=ANY($2)"
        )))
        .bind(provider)
        .bind(ids)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    if gone > 0 {
        save::choose(tx, ids).await?;
        items::changed_many(tx, ids).await?;
    }
    Ok(())
}

/// Take what a source says off every page, some records at a time. Returns how
/// many. The main text and picture are chosen again from what is left.
pub(super) async fn hide(pool: &PgPool, provider: &str) -> Result<u64> {
    sqlx::query("UPDATE source_rules SET public=false WHERE provider=$1")
        .bind(provider)
        .execute(pool)
        .await?;
    let (mut after, mut hidden) = (0, 0);
    loop {
        let ids: Vec<i32> = sqlx::query_scalar(
            "SELECT DISTINCT item_id FROM source_records WHERE provider=$1 AND item_id>$2
             ORDER BY item_id LIMIT 200",
        )
        .bind(provider)
        .bind(after)
        .fetch_all(pool)
        .await?;
        let Some(last) = ids.last() else { break };
        after = *last;
        let mut tx = pool.begin().await?;
        take(&mut tx, provider, &ids).await?;
        tx.commit().await?;
        hidden += ids.len() as u64;
    }
    Ok(hidden)
}
