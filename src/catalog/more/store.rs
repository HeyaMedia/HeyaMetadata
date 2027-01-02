//! Where the facts of a source are written, and for how long.

use anyhow::Result;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Reader, Record, Target, public};

/// The row of a source with its manners, for those that have none yet.
pub(crate) async fn register(pool: &PgPool, providers: &[&str]) -> Result<()> {
    for reader in providers.iter().filter_map(|name| super::reader(name)) {
        let manners = reader.manners();
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO providers(provider,interval_ms,slots) VALUES($1,$2,1) ON CONFLICT DO NOTHING",
        )
        .bind(reader.provider())
        .bind(manners.interval_ms)
        .execute(&mut *tx)
        .await?;
        // An operator can have set other days, so a row that is there stays.
        sqlx::query(
            "INSERT INTO source_rules(provider,keep_days) VALUES($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(reader.provider())
        .bind(manners.keep_days)
        .execute(&mut *tx)
        .await?;
        if let Some(jobs) = manners.jobs_a_day {
            sqlx::query(
                "INSERT INTO provider_budgets(provider,period,allowance)
                 SELECT $1,'rolling_day',$2
                 WHERE NOT EXISTS(SELECT FROM provider_budgets WHERE provider=$1)",
            )
            .bind(reader.provider())
            .bind(jobs)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// The item with this public ID, with what can prove a record to be it.
pub(super) async fn target(pool: &PgPool, id: Uuid) -> Result<Option<Target>> {
    Ok(sqlx::query_as(
        "SELECT i.id,i.kind::text AS section,i.title,i.disambiguation,i.date,
            CASE WHEN EXISTS(SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)
              THEN i.uuid::text END AS mbid,
            ARRAY(SELECT n.name FROM artist_credit_names n
              WHERE n.artist_credit_id=coalesce(s.artist_credit_id,a.artist_credit_id)
              ORDER BY n.position) AS artists,
            ARRAY(SELECT DISTINCT o.title FROM tracks t JOIN releases r ON r.item_id=t.release_id
              JOIN items o ON o.id=coalesce(r.album_id,r.item_id)
              WHERE t.song_id=i.id ORDER BY 1 LIMIT 50) AS albums,
            s.length_ms,coalesce(s.isrcs,'{}') AS isrcs,
            ARRAY(SELECT e.provider||' '||e.value FROM external_ids e
              WHERE e.item_id=i.id ORDER BY 1) AS ids,
            ARRAY(SELECT DISTINCT w.url FROM websites w
              WHERE w.item_id=i.id AND NOT w.ended ORDER BY 1) AS addresses
         FROM items i LEFT JOIN songs s ON s.item_id=i.id LEFT JOIN albums a ON a.item_id=i.id
         WHERE i.uuid=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// Keep what a source has for an item. What it had before goes.
pub(super) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    source: i32,
    item: i32,
    reader: &dyn Reader,
    record: &Record,
) -> Result<()> {
    forget(tx, source).await?;
    sqlx::query(
        "INSERT INTO source_records(source_id,item_id,provider,matched_by,external_id,title,url,
             sales,members,has_lyrics)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(source)
    .bind(item)
    .bind(reader.provider())
    .bind(record.matched_by.name())
    .bind(&record.external_id)
    .bind(&record.title)
    .bind(&record.url)
    .bind(record.sales)
    .bind(record.members)
    .bind(record.has_lyrics)
    .execute(&mut **tx)
    .await?;
    if let Some([instrumental, plain, synced, word]) = record.lyric_formats {
        sqlx::query(
            "INSERT INTO source_lyric_formats(source_id,instrumental,plain,synced,word_sync)
             VALUES($1,$2,$3,$4,$5)",
        )
        .bind(source)
        .bind(instrumental)
        .bind(plain)
        .bind(synced)
        .bind(word)
        .execute(&mut **tx)
        .await?;
        if public::allowed(tx, reader.provider()).await? {
            crate::items::changed(tx, item).await?;
        }
        return Ok(());
    }
    super::clips::save(tx, source, record).await?;
    if !record.clips.is_empty() {
        // A search result is no evidence for a new ID of the artist.
        return Ok(());
    }
    let other = &record.relations;
    if !other.is_empty() {
        sqlx::query(
            "INSERT INTO source_relations(source_id,type,external_id,title,artists,url)
             SELECT $1,* FROM unnest($2::text[],$3::text[],$4::text[],$5::text[],$6::text[])
             ON CONFLICT DO NOTHING",
        )
        .bind(source)
        .bind(other.iter().map(|r| r.kind).collect::<Vec<_>>())
        .bind(other.iter().map(|r| &r.external_id).collect::<Vec<_>>())
        .bind(other.iter().map(|r| &r.title).collect::<Vec<_>>())
        .bind(other.iter().map(|r| &r.artists).collect::<Vec<_>>())
        .bind(other.iter().map(|r| &r.url).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await?;
    }
    for concert in &record.concerts {
        let id: Option<i32> = sqlx::query_scalar(
            "INSERT INTO source_concerts(source_id,external_id,day,starts_at,status,title,tour,
                 venue,city,country,url,local_time)
             VALUES($1,$2,$3::text::date,$4::text::timestamptz,$5,$6,$7,$8,$9,$10,$11,$12::text::time)
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(source)
        .bind(&concert.external_id)
        .bind(&concert.day)
        .bind(&concert.starts_at)
        .bind(concert.status)
        .bind(&concert.title)
        .bind(&concert.tour)
        .bind(&concert.venue)
        .bind(&concert.city)
        .bind(&concert.country)
        .bind(&concert.url)
        .bind(&concert.local_time)
        .fetch_optional(&mut **tx)
        .await?;
        let songs = &concert.songs;
        if let Some(id) = id
            && !songs.is_empty()
        {
            sqlx::query(
                "INSERT INTO source_concert_songs(concert_id,title,part,original_artist,note,tape,position)
                 SELECT $1,w.* FROM unnest($2::text[],$3::text[],$4::text[],$5::text[],$6::bool[])
                   WITH ORDINALITY w",
            )
            .bind(id)
            .bind(songs.iter().map(|s| &s.title).collect::<Vec<_>>())
            .bind(songs.iter().map(|s| &s.part).collect::<Vec<_>>())
            .bind(songs.iter().map(|s| &s.original_artist).collect::<Vec<_>>())
            .bind(songs.iter().map(|s| &s.note).collect::<Vec<_>>())
            .bind(songs.iter().map(|s| s.tape).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await?;
        }
    }
    if public::allowed(tx, reader.provider()).await? {
        public::write(tx, item, reader.provider(), record).await?;
    }
    Ok(())
}

/// An answer that says the same as before starts the days it is kept anew.
/// False: there is no record of it.
pub(super) async fn seen(tx: &mut Transaction<'_, Postgres>, source: i32) -> Result<bool> {
    let known = sqlx::query("UPDATE source_records SET read_at=now() WHERE source_id=$1")
        .bind(source)
        .execute(&mut **tx)
        .await?;
    Ok(known.rows_affected() > 0)
}

pub(super) async fn forget(tx: &mut Transaction<'_, Postgres>, source: i32) -> Result<()> {
    sqlx::query("DELETE FROM source_records WHERE source_id=$1")
        .bind(source)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Delete what a source may be kept for only some days, answers included, and
/// the notes that nobody looks at any more.
pub(super) async fn tidy(pool: &PgPool) -> Result<u64> {
    let gone = sqlx::query(
        "DELETE FROM sources s USING source_rules r
         WHERE r.provider=s.provider AND r.keep_days IS NOT NULL AND s.state<>'running'
           AND (s.provider<>'youtube' OR s.section='artist_videos')
           AND coalesce(
             greatest((SELECT c.read_at FROM source_records c WHERE c.source_id=s.id),
                      (SELECT a.received_at FROM answers a WHERE a.source_id=s.id)),
             s.checked_at)<now()-make_interval(days=>r.keep_days)",
    )
    .execute(pool)
    .await?
    .rows_affected();
    sqlx::query(
        "DELETE FROM refused_answers a USING source_rules r
         WHERE r.provider=a.provider AND a.refused_at<now()-make_interval(days=>coalesce(r.keep_days,30))",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM source_reads WHERE id IN (
           SELECT id FROM (SELECT id,row_number() OVER (PARTITION BY provider,section ORDER BY id DESC) AS n
             FROM source_reads) r WHERE n>500)",
    )
    .execute(pool)
    .await?;
    Ok(gone)
}

/// Delete all that came from a source, in small steps so that nobody waits. The
/// source itself stays known. Returns how many answers went.
pub(super) async fn remove(pool: &PgPool, provider: &str) -> Result<u64> {
    public::hide(pool, provider).await?;
    let mut all = 0;
    loop {
        let gone = sqlx::query(
            "DELETE FROM sources WHERE id IN (SELECT id FROM sources WHERE provider=$1 LIMIT 500)",
        )
        .bind(provider)
        .execute(pool)
        .await?
        .rows_affected();
        if gone == 0 {
            break;
        }
        all += gone;
    }
    for table in ["refused_answers", "source_reads", "source_canaries"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE provider=$1"
        )))
        .bind(provider)
        .execute(pool)
        .await?;
    }
    Ok(all)
}
