//! More sources of music facts, each in a file of its own. A [`Reader`] says how
//! a source is asked and what an answer contains. Everything else is the same
//! for all: spacing and budget, the kept answer, the contract, closing a source
//! whose answers changed, the daily check and saving.
//!
//! To add a source: write its reader, add it to [`READERS`], and to the list of
//! those on trial in `movies/provider/config.rs`. Note its terms in
//! `docs/providers.md`.

pub(crate) mod audiodb;
mod canary;
mod clips;
pub(crate) mod commands;
mod contract;
mod genius;
pub(crate) mod lrclib;
mod moods;
pub(crate) mod news;
mod public;
mod run;
mod setlistfm;
mod store;
mod ticketmaster;
pub(crate) mod wikidata;
mod wikipedia;

use anyhow::Result;
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(crate) use canary::keep;
pub(crate) use run::{Answer, Job, work};
pub(crate) use store::register;

const READERS: &[&dyn Reader] = &[
    &audiodb::AudioDb,
    &clips::Imvdb,
    &genius::Genius,
    &lrclib::Lrclib,
    &news::News,
    &setlistfm::SetlistFm,
    &ticketmaster::Ticketmaster,
    &wikidata::WikidataFacts,
    &wikipedia::Wikipedia,
];

pub(crate) fn reader(provider: &str) -> Option<&'static dyn Reader> {
    READERS.iter().copied().find(|r| r.provider() == provider)
}

/// Playback keeps its own YouTube handler. Only artist searches use this reader.
pub(crate) fn for_job(provider: &str, section: &str) -> Option<&'static dyn Reader> {
    if provider == "youtube" && section == "artist_videos" {
        return Some(&clips::Youtube);
    }
    reader(provider)
}

/// How a source is asked.
pub(crate) struct Manners {
    /// Between the starts of two requests.
    pub interval_ms: i32,
    /// Jobs in 24 hours. A second request of one job does not count.
    pub jobs_a_day: Option<i32>,
    /// For how many days its terms allow keeping it. None: for good.
    pub keep_days: Option<i32>,
    /// After how many days a new demand asks again.
    pub again_after_days: i32,
}

pub(crate) trait Reader: Sync {
    fn provider(&self) -> &'static str;
    fn manners(&self) -> Manners;
    /// The kinds of item that it has records for: `artist`, `album`, `song`.
    fn sections(&self) -> &'static [&'static str];
    /// The key, from the environment. None: it cannot be asked.
    fn secret(&self) -> Option<String>;
    /// False where a rejected key looks like a refusal of the request.
    fn keyed(&self) -> bool {
        true
    }
    /// Whether HTTP 404 says that there is no such record.
    fn not_found_is_missing(&self) -> bool {
        true
    }
    /// The next request for an item. `step` is what [`Read::Next`] named. None:
    /// nothing is known that it could be found by.
    fn ask(&self, target: &Target, step: Option<&str>, secret: &str) -> Option<Request>;
    /// What an answer with status 200 says.
    fn read(&self, target: &Target, step: Option<&str>, body: &[u8]) -> Read;
    /// The answer as it may be kept, for one that holds more than we may have.
    fn kept(&self, body: &[u8]) -> Vec<u8> {
        body.to_vec()
    }
    /// Three to five well-known records, read each day and compared.
    fn canaries(&self) -> Vec<Canary>;
}

/// An address, built from parts so that a test can look at them. It is never
/// written to a log, as it can hold the key.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Request {
    pub host: &'static str,
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub bearer: Option<String>,
    pub header: Option<(&'static str, String)>,
}

/// The item that a record is wanted for, with everything that proves it.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
#[allow(dead_code, reason = "for the sources that have no MusicBrainz IDs")]
pub(crate) struct Target {
    #[sqlx(rename = "id")]
    pub item: i32,
    pub section: String,
    pub title: String,
    /// What tells it from others of its name, such as "live, 1999".
    pub disambiguation: Option<String>,
    pub date: Option<String>,
    /// Its MusicBrainz ID, where MusicBrainz has the record.
    pub mbid: Option<String>,
    pub artists: Vec<String>,
    /// Albums that a song is on.
    pub albums: Vec<String>,
    pub length_ms: Option<i32>,
    pub isrcs: Vec<String>,
    /// IDs elsewhere, as `provider value`.
    pub ids: Vec<String>,
    /// Web addresses that a trusted source names.
    pub addresses: Vec<String>,
}

#[allow(dead_code, reason = "for the sources that have no MusicBrainz IDs")]
impl Target {
    /// The IDs that the item has at a provider.
    pub fn ids<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = &'a str> {
        self.ids
            .iter()
            .filter_map(move |id| id.split_once(' ').filter(|id| id.0 == provider))
            .map(|id| id.1)
    }
}

/// What an answer says.
#[derive(Debug)]
pub(crate) enum Read {
    Record(Box<Record>),
    Missing,
    /// Another request is needed, such as for the record that a search found.
    Next(String),
    /// It breaks the contract, and why. Nothing of it is used.
    Broken(String),
}

/// How the record was proven to be this item.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code, reason = "TheAudioDB is only asked by ID")]
pub(crate) enum Proof {
    Id,
    Isrc,
    Link,
    Name,
}

impl Proof {
    fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Isrc => "isrc",
            Self::Link => "link",
            Self::Name => "name",
        }
    }
}

/// Everything that a source says of one item. It is the same for all sources, so
/// that one place decides where each fact is written.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Record {
    pub matched_by: Proof,
    pub external_id: String,
    pub title: String,
    pub url: Option<String>,
    pub sales: Option<i64>,
    pub members: Option<i16>,
    /// Whether the source has lyrics. Their text is never kept.
    pub has_lyrics: Option<bool>,
    /// Instrumental, plain, line-synced and word-synced, in that order.
    pub lyric_formats: Option<[bool; 4]>,
    /// Out of ten.
    pub score: Option<f64>,
    pub votes: Option<i64>,
    /// Formed, born or released.
    pub began: Option<String>,
    pub ended: Option<String>,
    /// ISO 3166-1, two letters.
    pub country: Option<String>,
    /// The place as the source writes it.
    pub origin: Option<String>,
    pub label: Option<String>,
    pub format: Option<String>,
    pub names: Vec<String>,
    /// IDs elsewhere, by provider.
    pub ids: Vec<(String, String)>,
    pub texts: Vec<Text>,
    /// `genre`, `style`, `mood`, `theme`, `speed` or `tag`, and the name.
    pub tags: Vec<(&'static str, String)>,
    pub pictures: Vec<Picture>,
    pub websites: Vec<(&'static str, String)>,
    pub videos: Vec<Video>,
    pub clips: Vec<clips::Clip>,
    pub credits: Vec<Credit>,
    pub relations: Vec<Relation>,
    pub concerts: Vec<Concert>,
    /// Of a feed, which has no other facts.
    pub news: Vec<news::Story>,
    /// Of Wikidata, which has no other facts here.
    pub entities: Vec<wikidata::Entity>,
    /// How many fields such a record usually fills, and how many it did.
    pub expected: i16,
    pub filled: i16,
}

impl Record {
    pub fn new(matched_by: Proof, external_id: String, title: String) -> Self {
        Self {
            matched_by,
            external_id,
            title,
            url: None,
            sales: None,
            members: None,
            has_lyrics: None,
            lyric_formats: None,
            score: None,
            votes: None,
            began: None,
            ended: None,
            country: None,
            origin: None,
            label: None,
            format: None,
            names: Vec::new(),
            ids: Vec::new(),
            texts: Vec::new(),
            tags: Vec::new(),
            pictures: Vec::new(),
            websites: Vec::new(),
            videos: Vec::new(),
            clips: Vec::new(),
            credits: Vec::new(),
            relations: Vec::new(),
            concerts: Vec::new(),
            entities: Vec::new(),
            news: Vec::new(),
            expected: 0,
            filled: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Text {
    /// `biography`, `overview`, `review` or `story`.
    pub kind: &'static str,
    pub language: Option<&'static str>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Picture {
    pub kind: &'static str,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Video {
    pub site: &'static str,
    pub key: String,
    pub director: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Credit {
    pub role: String,
    pub name: String,
    /// The person's ID at the source.
    pub external_id: Option<String>,
}

/// Another record there, such as the song that this one samples.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Relation {
    pub kind: &'static str,
    pub external_id: String,
    pub title: String,
    pub artists: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Concert {
    pub external_id: String,
    /// The date at the place, as `2026-12-28`.
    pub day: String,
    /// The moment it starts, in RFC 3339.
    pub starts_at: Option<String>,
    /// The same on the clocks of the place, as `20:00`.
    pub local_time: Option<String>,
    /// `planned`, `moved`, `postponed`, `cancelled` or `over`.
    pub status: &'static str,
    pub title: Option<String>,
    pub tour: Option<String>,
    pub venue: Option<String>,
    pub city: Option<String>,
    pub country: Option<String>,
    pub url: Option<String>,
    pub songs: Vec<ConcertSong>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConcertSong {
    pub title: String,
    /// Such as an encore.
    pub part: Option<String>,
    pub original_artist: Option<String>,
    pub note: Option<String>,
    /// Played from a tape, not by them.
    pub tape: bool,
}

/// A well-known record and what must be true of it.
pub(crate) struct Canary {
    pub name: &'static str,
    pub target: Target,
    /// What is expected in words, and the check.
    pub expect: &'static [(&'static str, fn(&Record) -> bool)],
}

/// Queue the records of a source for these items. What was asked lately stays.
/// Returns how many wait now.
pub(crate) async fn ask(pool: &PgPool, reader: &dyn Reader, items: &[Uuid]) -> Result<u64> {
    Ok(sqlx::query(
        "INSERT INTO sources AS s(provider,section,key,state,retry_at)
         SELECT DISTINCT $1,i.kind::text,i.uuid::text,'waiting',now()
         FROM items i WHERE i.uuid=ANY($2) AND i.kind::text=ANY($3)
         ON CONFLICT(provider,section,key,language_id) DO UPDATE
           SET state='waiting',attempts=0,error=NULL,retry_at=now()
           WHERE s.state IN ('ready','missing','failed')
             AND s.checked_at<now()-make_interval(days=>CASE s.state WHEN 'failed' THEN 1 ELSE $4 END)",
    )
    .bind(reader.provider())
    .bind(items)
    .bind(reader.sections())
    .bind(reader.manners().again_after_days)
    .execute(pool)
    .await?
    .rows_affected())
}

/// They may be kept only for days, so nobody but `/v1/artists/{id}/concerts`
/// asks them.
pub(crate) const CONCERTS: [&str; 2] = ["setlistfm", "ticketmaster"];

/// Last.fm allows about 50,000 requests a month, and others need it too.
const LASTFM_A_DAY: i64 = 1000;

/// Queue what these sources may add to an item that somebody opens. Only those
/// that may show it are asked, and each once.
///
/// It leaves out a source that has its row before it writes. An insert that
/// meets a row waits for the worker that is saving that source, and that worker
/// can wait for this one: for its source, or for the item.
pub(crate) async fn plan(tx: &mut Transaction<'_, Postgres>, item: i32) -> Result<()> {
    let public: Vec<String> = sqlx::query_scalar(
        "SELECT r.provider FROM source_rules r JOIN providers p USING(provider)
         WHERE (r.public OR r.provider='genius') AND r.closed_at IS NULL
           AND NOT p.paused AND p.blocked_until IS DISTINCT FROM 'infinity' ORDER BY 1",
    )
    .fetch_all(&mut **tx)
    .await?;
    let kept = |name: &&String| !CONCERTS.contains(&name.as_str());
    for reader in public.iter().filter(kept).filter_map(|name| reader(name)) {
        if reader.provider() == "imvdb" {
            clips::linked(tx, item).await?;
            continue;
        }
        if matches!(reader.provider(), "lrclib" | "genius") {
            // Only index a recording that somebody opens. Genius remains a
            // private reader and can never publish its full catalogue data.
            sqlx::query(
                "INSERT INTO sources AS prev(provider,section,key,state,retry_at)
                 SELECT $1,'song',i.uuid::text,'waiting',now() FROM songs o
                 JOIN items i ON i.id=o.item_id JOIN musicbrainz_records m ON m.item_id=i.id
                 WHERE o.item_id=$2 AND NOT o.is_video AND o.length_ms>0
                   AND EXISTS (SELECT FROM artist_credit_names n WHERE n.artist_credit_id=o.artist_credit_id)
                   AND ($1<>'lrclib' OR NOT EXISTS (SELECT FROM artist_credit_names n
                       WHERE n.artist_credit_id=o.artist_credit_id AND n.position>0))
                   AND NOT EXISTS (SELECT FROM sources s
                       WHERE s.provider=$1 AND s.section='song' AND s.key=i.uuid::text
                         AND NOT (s.state IN ('ready','missing','failed') AND s.checked_at<now()-
                           make_interval(days=>CASE s.state WHEN 'failed' THEN 1 WHEN 'missing' THEN 14 ELSE $3 END)))
                 ON CONFLICT(provider,section,key,language_id) DO UPDATE
                   SET state='waiting',attempts=0,error=NULL,retry_at=now()
                   WHERE prev.state IN ('ready','missing','failed') AND prev.checked_at<now()-
                     make_interval(days=>CASE prev.state WHEN 'failed' THEN 1 WHEN 'missing' THEN 14 ELSE $3 END)",
            )
            .bind(reader.provider())
            .bind(item)
            .bind(reader.manners().again_after_days)
            .execute(&mut **tx)
            .await?;
            continue;
        }
        // An article only fills a gap, so it is not asked for beside a text.
        let gap = reader.provider() == "wikipedia";
        sqlx::query(
            "INSERT INTO sources(provider,section,key,state,retry_at)
             SELECT $1,i.kind::text,i.uuid::text,'waiting',now()
             FROM items i JOIN musicbrainz_records m ON m.item_id=i.id
             WHERE i.id=$2 AND i.kind::text=ANY($3) AND NOT ($4 AND EXISTS(
               SELECT FROM descriptions d WHERE d.item_id=i.id AND d.type='biography'))
               AND NOT EXISTS (SELECT FROM sources s
                 WHERE s.provider=$1 AND s.section=i.kind::text AND s.key=i.uuid::text)
             ON CONFLICT DO NOTHING",
        )
        .bind(reader.provider())
        .bind(item)
        .bind(reader.sections())
        .bind(gap)
        .execute(&mut **tx)
        .await?;
    }
    // Last of all Last.fm, once nobody else can still bring a text.
    sqlx::query(
        "INSERT INTO sources(item_id,provider,section,key,state,retry_at)
         SELECT i.id,'lastfm','artist',i.uuid::text,'waiting',now()
         FROM items i JOIN musicbrainz_records m ON m.item_id=i.id
         WHERE i.id=$1 AND i.kind='artist' AND i.uuid<>$3
           AND NOT EXISTS(SELECT FROM descriptions d WHERE d.item_id=i.id AND d.type='biography')
           AND NOT EXISTS(SELECT FROM sources s WHERE s.provider='lastfm' AND s.section='artist'
             AND s.key=i.uuid::text)
           AND NOT EXISTS(SELECT FROM sources s WHERE s.state IN ('waiting','running')
             AND (s.provider='discogs' AND s.item_id=i.id
               OR s.provider IN ('wikipedia','audiodb') AND s.section='artist' AND s.key=i.uuid::text))
           AND EXISTS(SELECT FROM providers p WHERE p.provider='lastfm' AND NOT p.paused
             AND p.blocked_until IS DISTINCT FROM 'infinity')
           AND (SELECT coalesce(sum(c.count),0) FROM provider_charges c
             WHERE c.provider='lastfm' AND c.started_at>now()-interval '24 hours')<$2
         ON CONFLICT DO NOTHING",
    )
    .bind(item)
    .bind(LASTFM_A_DAY)
    .bind(crate::catalog::music::VARIOUS_ARTISTS)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
