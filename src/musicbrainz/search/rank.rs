//! A narrow, disposable index for release-date paging over the published mirror.
use super::Mirror;
use crate::archive::ClickHouse;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, OnceCell};
use uuid::Uuid;

const CREATE: &str = "CREATE TABLE IF NOT EXISTS heya_mb_artist_rank
    (generation FixedString(64), marker UInt8, build UUID, mbid UUID,
     title String, latest String, total UInt64, built DateTime,
     PROJECTION by_artist (
        SELECT generation,marker,build,mbid,latest ORDER BY generation,marker,build,mbid))
    ENGINE=MergeTree PARTITION BY generation
    ORDER BY (generation,marker,build,latest,mbid)
    TTL built + INTERVAL 6 HOUR DELETE SETTINGS ttl_only_drop_parts=1";

static READY: OnceCell<()> = OnceCell::const_new();
static BUILD: Mutex<()> = Mutex::const_new(());

pub(crate) struct Rank {
    generation: String,
    build: Uuid,
    pub total: i64,
}

impl Rank {
    pub fn rows(&self) -> String {
        format!(
            "FROM heya_mb_artist_rank WHERE generation='{}' AND marker=0 AND build='{}'",
            self.generation, self.build
        )
    }

    async fn read(db: &ClickHouse, generation: &str) -> Result<Option<Self>> {
        let response = db
            .query(
                &format!(
                    "SELECT build,total FROM heya_mb_artist_rank
                     WHERE generation='{generation}' AND marker=1
                       AND built>now()-INTERVAL 5 HOUR
                     ORDER BY build DESC LIMIT 1 FORMAT TSV"
                ),
                &[],
                vec![],
            )
            .await?;
        let Some((build, total)) = response.trim_end().split_once('\t') else {
            return Ok(None);
        };
        Ok(Some(Self {
            generation: generation.into(),
            build: build.parse()?,
            total: total.parse()?,
        }))
    }
}

impl Mirror {
    pub(crate) async fn rank(&self) -> Result<Rank> {
        READY
            .get_or_try_init(|| self.db.execute(CREATE, vec![]))
            .await?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let today = now / 86_400;
        let generation = hex::encode(Sha256::digest(format!("{today}:{}", self.batches)));
        if let Some(rank) = Rank::read(&self.db, &generation).await? {
            return Ok(rank);
        }

        // The build outlives a cancelled HTTP request. Each build has its own
        // key and a completion marker, so a failed insert or another server
        // building concurrently cannot publish a partial page.
        let cutoff = format!("toString(addDays(toDate('1970-01-01'),{today}))");
        let groups = self.current_kind("1", "'release-group'");
        let artists = self.current_kind("1", "'artist'");
        let releases = self
            .has("release")
            .then(|| self.current_kind("1", "'release'"));
        tokio::spawn(async move {
            let _guard = BUILD.lock().await;
            let db = ClickHouse::connect()?;
            if let Some(rank) = Rank::read(&db, &generation).await? {
                return Ok(rank);
            }
            let build = Uuid::new_v4();
            let valid = format!("match(date,'^[0-9]{{4}}(-[0-9]{{2}}){{0,2}}$') AND date<={cutoff}");
            // Release editions inherit the release group's credits. Take the
            // latest eligible edition before joining to avoid multiplying credits.
            let (edition_join, edition_date) = if let Some(releases) = releases {
                (
                    format!(
                        "LEFT ANY JOIN (SELECT assumeNotNull(album_group) AS release_group,
                         maxIf(date,{valid}) AS latest_edition {releases}
                         AND album_group IS NOT NULL GROUP BY release_group) e ON g.mbid=e.release_group"
                    ),
                    ",e.latest_edition",
                )
            } else {
                (String::new(), "")
            };
            let sql = format!(
                "INSERT INTO heya_mb_artist_rank
                 WITH dates AS (
                    SELECT arrayJoin(g.credits) AS artist, max(greatest(g.latest{edition_date})) AS latest
                    FROM (SELECT mbid,credits,if({valid},date,'') AS latest {groups}) g
                    {edition_join}
                    GROUP BY artist
                 )
                 SELECT '{generation}',0,toUUID('{build}'),a.mbid,a.title,d.latest,0,toDateTime({now})
                 FROM (SELECT mbid,title {artists}) a
                 LEFT ANY JOIN dates d ON a.mbid=d.artist
                 SETTINGS max_threads=2,max_memory_usage=6000000000,
                          max_bytes_before_external_group_by=1000000000"
            );
            db.execute(&sql, vec![]).await.context("build MusicBrainz artist rank")?;
            db.execute(
                &format!(
                    "INSERT INTO heya_mb_artist_rank
                     SELECT '{generation}',1,toUUID('{build}'),toUUID('00000000-0000-0000-0000-000000000000'),
                            '','',count(),toDateTime({now})
                     FROM heya_mb_artist_rank
                     WHERE generation='{generation}' AND marker=0 AND build='{build}'
                     SETTINGS max_threads=2"
                ),
                vec![],
            )
            .await?;
            Rank::read(&db, &generation).await?.context("missing artist rank")
        })
        .await?
    }

    pub(crate) fn artist_identity_count(&self) -> String {
        format!(
            "SELECT uniqExact(mbid) FROM heya_musicbrainz WHERE kind='artist'
             AND batch IN ({}) AND mbid IN (
                 SELECT musicbrainz FROM catalog_rows WHERE kind='artist' AND musicbrainz IS NOT NULL)",
            self.batches
        )
    }
}
