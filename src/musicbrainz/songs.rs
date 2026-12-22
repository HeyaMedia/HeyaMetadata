//! Songs by title. MusicBrainz lists most recordings only inside its release
//! documents, so index each one there. A view adds the hourly changes, and one
//! background pass adds the releases that were saved before the index existed.
use super::columnar::Mirror;
use crate::{
    archive::ClickHouse,
    catalog::{lookup::name_key, search, store_search},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use uuid::Uuid;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS heya_mb_song (
    name String CODEC(ZSTD(3)), recording UUID, release UUID, sequence UInt64,
    title String CODEC(ZSTD(3)), credit String CODEC(ZSTD(3)), credit_name String CODEC(ZSTD(3)),
    length UInt32, isrcs Array(String), note String CODEC(ZSTD(3)), video UInt8,
    INDEX by_recording recording TYPE bloom_filter(0.01),
    INDEX by_isrc isrcs TYPE bloom_filter(0.01))
    ENGINE=ReplacingMergeTree(sequence) ORDER BY (name,recording,release)";
/// Where the background pass is. The row with done=1 ends it.
const BUILD: &str = "CREATE TABLE IF NOT EXISTS heya_mb_song_build
    (step UInt32, cursor UUID, done UInt8) ENGINE=MergeTree ORDER BY step";
const SLICE: u32 = 40_000;
const PARALLEL: usize = 3;
const KINDS: &str = "'release','recording'";

static READY: AtomicBool = AtomicBool::new(false);

pub(crate) fn ready() -> bool {
    READY.load(Ordering::Relaxed)
}

fn extract(rows: &str) -> String {
    format!(
        "SELECT {} AS name,toUUIDOrZero(JSONExtractString(song,'id')) AS recording,
            release,sequence,JSONExtractString(song,'title') AS title,
            arrayStringConcat(arrayMap(c->concat(JSONExtractString(c,'name'),JSONExtractString(c,'joinphrase')),
                JSONExtractArrayRaw(song,'artist-credit'))) AS credit,
            {} AS credit_name,
            toUInt32(JSONExtractUInt(song,'length')) AS length,
            JSONExtract(song,'isrcs','Array(String)') AS isrcs,
            JSONExtractString(song,'disambiguation') AS note,
            toUInt8(JSONExtractBool(song,'video')) AS video
         FROM (SELECT mbid AS release,sequence,arrayJoin(if(kind='release',
                arrayMap(t->JSONExtractRaw(t,'recording'),arrayFlatten(
                    arrayMap(m->JSONExtractArrayRaw(m,'tracks'),JSONExtractArrayRaw(body,'media')))),
                [body])) AS song
              {rows})
         WHERE recording!=toUUID('00000000-0000-0000-0000-000000000000') AND name!=''",
        search::fold("title"),
        search::fold("credit"),
    )
}

/// Build the index in the background. Searches use it once it is complete.
pub(crate) async fn maintain(
    pool: sqlx::PgPool,
    stop: tokio_util::sync::CancellationToken,
) -> Result<()> {
    loop {
        let result = tokio::select! {
            _=stop.cancelled()=>return Ok(()),
            result=build(&pool)=>result,
        };
        match result {
            Ok(true) => {
                READY.store(true, Ordering::Relaxed);
                stop.cancelled().await;
                return Ok(());
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not index the songs of MusicBrainz"),
        }
        tokio::select! {
            _=stop.cancelled()=>return Ok(()),
            _=tokio::time::sleep(Duration::from_secs(15))=>{}
        }
    }
}

async fn build(pool: &sqlx::PgPool) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let leader: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(18293431,10)")
        .fetch_one(&mut *tx)
        .await?;
    if !leader {
        return Ok(false);
    }
    let Some(mirror) = Mirror::published().await?.filter(|m| m.has("release")) else {
        return Ok(false);
    };
    let db = &mirror.db;
    super::direct::report(db).await?;
    db.execute(TABLE, vec![]).await.context("song table")?;
    db.execute(BUILD, vec![]).await?;
    // The view comes first. Whatever arrives during the pass is then covered.
    db.execute(
        &format!(
            "CREATE MATERIALIZED VIEW IF NOT EXISTS heya_mb_song_view TO heya_mb_song AS {}",
            extract(&format!("FROM heya_musicbrainz WHERE kind IN ({KINDS})"))
        ),
        vec![],
    )
    .await
    .context("song view")?;
    let last = db
        .query(
            "SELECT step,toString(cursor),done FROM heya_mb_song_build ORDER BY step DESC LIMIT 1
             FORMAT JSONCompactEachRow",
            &[],
            vec![],
        )
        .await?;
    let (mut step, mut cursor, done): (u32, Uuid, u8) = if last.trim().is_empty() {
        (0, Uuid::nil(), 0)
    } else {
        serde_json::from_str(last.trim())?
    };
    if done == 1 {
        return Ok(true);
    }
    tracing::info!(slices = step, "indexing the songs of MusicBrainz");
    // Follow the primary key within each kind. The two kinds never overlap,
    // so the small one is added whole after the last release.
    let mut last = false;
    while !last {
        let mut slices = Vec::new();
        for _ in 0..PARALLEL {
            let bound = slice_end(db, &mirror, cursor).await?;
            let upper = bound.map_or_else(String::new, |id| format!("AND mbid<='{id}'"));
            slices.push(format!(
                "FROM heya_musicbrainz WHERE kind='release' AND batch IN ({}) AND mbid>'{cursor}' {upper}",
                mirror.batches
            ));
            let Some(next) = bound else {
                last = true;
                break;
            };
            cursor = next;
        }
        let count = slices.len() as u32;
        let run = async |at: usize| match slices.get(at) {
            Some(rows) => insert(db, rows).await,
            None => Ok(()),
        };
        tokio::try_join!(run(0), run(1), run(2))?;
        step += count;
        tracing::info!(slices = step, "indexed songs from MusicBrainz releases");
        if !last {
            mark(db, step, cursor, 0).await?;
        }
    }
    if mirror.has("recording") {
        insert(
            db,
            &format!(
                "FROM heya_musicbrainz WHERE kind='recording' AND batch IN ({})",
                mirror.batches
            ),
        )
        .await?;
    }
    mark(db, step + 1, cursor, 1).await?;
    tracing::info!("the songs of MusicBrainz are indexed");
    Ok(true)
}

async fn insert(db: &ClickHouse, rows: &str) -> Result<()> {
    db.execute(
        &format!(
            "INSERT INTO heya_mb_song (name,recording,release,sequence,title,credit,credit_name,length,isrcs,note,video)
             {} SETTINGS max_threads=4,max_insert_threads=2",
            extract(rows)
        ),
        vec![],
    )
    .await
    .context("song slice")
}

async fn mark(db: &ClickHouse, step: u32, cursor: Uuid, done: u8) -> Result<()> {
    db.execute(
        &format!("INSERT INTO heya_mb_song_build VALUES ({step},'{cursor}',{done})"),
        vec![],
    )
    .await
}

async fn slice_end(db: &ClickHouse, mirror: &Mirror, after: Uuid) -> Result<Option<Uuid>> {
    let id = db
        .query(
            &format!(
                "SELECT toString(mbid) FROM heya_musicbrainz WHERE kind='release' AND batch IN ({})
                 AND mbid>'{after}' ORDER BY mbid LIMIT 1 OFFSET {SLICE}
                 SETTINGS optimize_read_in_order=1 FORMAT TSV",
                mirror.batches
            ),
            &[],
            vec![],
        )
        .await?;
    Ok(id.trim().parse().ok())
}

impl Mirror {
    /// None until the index is complete.
    pub(super) async fn songs(
        &self,
        title: &str,
        artist: Option<&str>,
        isrc: Option<&str>,
        limit: usize,
    ) -> Result<Option<Vec<Value>>> {
        if !self.indexed().await? {
            return Ok(None);
        }
        let quoted = |values: Vec<String>| {
            let list: Vec<_> = values.iter().map(|v| format!("'{v}'")).collect();
            format!("[{}]", list.join(","))
        };
        let artists = artist.map(store_search::artist_keys).unwrap_or_default();
        let (clean, _) = store_search::split_featured(title);
        let key = name_key(&clean);
        let filter = if isrc.is_some() {
            "has(isrcs,{isrc:String})"
        } else if key.is_empty() {
            return Ok(Some(Vec::new()));
        } else if artists.is_empty() {
            "startsWith(name,{key:String})"
        } else {
            "(name IN ({key:String},{full:String}) OR startsWith(name,concat({key:String},'feat')))
             AND arrayExists(a->position(credit_name,a)>0,{artists:Array(String)})"
        };
        let sql = format!(
            "WITH hits AS (SELECT * FROM heya_mb_song WHERE {filter} LIMIT 20000)
             SELECT toString(recording),any(title),any(credit),any(length),any(note),max(video),
                    arrayDistinct(arrayFlatten(groupArray(isrcs))),
                    arrayMap(r->toString(r),groupUniqArray(20)(release)),uniq(release) AS found,
                    any(name)!={{key:String}} AS partial
             FROM hits WHERE (release,sequence) IN (
                SELECT mbid,max(sequence) FROM heya_musicbrainz
                WHERE kind IN ({KINDS}) AND mbid IN (SELECT release FROM hits) AND batch IN ({})
                GROUP BY kind,mbid)
             GROUP BY recording ORDER BY partial,found DESC,recording LIMIT {limit}
             SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow",
            self.batches
        );
        let text = self
            .db
            .query(
                &sql,
                &[
                    ("key", &key),
                    ("full", &name_key(title)),
                    ("isrc", isrc.unwrap_or_default()),
                    ("artists", &quoted(artists)),
                ],
                vec![],
            )
            .await?;
        type Row = (
            Uuid,
            String,
            String,
            i64,
            String,
            u8,
            Vec<String>,
            Vec<Uuid>,
            u64,
            u8,
        );
        text.lines()
            .map(|line| {
                let (id, title, credit, length, note, video, isrcs, releases, ..): Row =
                    serde_json::from_str(line)?;
                let releases: Vec<_> = releases.iter().map(|id| json!({"id": id})).collect();
                Ok(json!({
                    "id": id, "title": title, "disambiguation": note, "video": video == 1,
                    "length": (length > 0).then_some(length), "isrcs": isrcs,
                    "artist-credit": [{"name": credit}], "releases": releases,
                }))
            })
            .collect::<Result<_>>()
            .map(Some)
    }

    /// Releases whose documents hold this recording.
    pub(super) async fn song_releases(&self, recording: Uuid) -> Result<Vec<Uuid>> {
        if !self.indexed().await? {
            return Ok(Vec::new());
        }
        let text = self
            .db
            .query(
                "SELECT DISTINCT toString(release) FROM heya_mb_song
                 WHERE recording={id:UUID} ORDER BY release LIMIT 3 FORMAT TSV",
                &[("id", &recording.to_string())],
                vec![],
            )
            .await?;
        Ok(text.lines().filter_map(|id| id.parse().ok()).collect())
    }

    async fn indexed(&self) -> Result<bool> {
        if READY.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let done = self
            .db
            .query(
                "SELECT count() FROM system.tables WHERE database=currentDatabase()
                 AND name='heya_mb_song_build' FORMAT TSV",
                &[],
                vec![],
            )
            .await?;
        if done.trim() != "1" {
            return Ok(false);
        }
        let done = self
            .db
            .query(
                "SELECT max(done) FROM heya_mb_song_build FORMAT TSV",
                &[],
                vec![],
            )
            .await?;
        let done = done.trim() == "1";
        READY.store(done, Ordering::Relaxed);
        Ok(done)
    }
}
