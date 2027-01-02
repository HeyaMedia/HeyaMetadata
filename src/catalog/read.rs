//! The API's record and links of items, read from the tables in one language.
//! The number of statements does not depend on the number of items.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Result;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, FromRow, PgPool, types::Json};
use uuid::Uuid;

use super::anime::{absolute, order};
use super::{
    kind::derived_kind,
    model::*,
    save::{BEHIND, TRUST},
};

/// Release groups of one artist in a record. A page of links shows fewer.
const LISTED: i64 = 10_000;

pub(crate) struct Stored {
    pub item_id: i32,
    /// Grows with every change of the item.
    pub revision: i64,
    /// Languages that the item has a name or text in.
    pub languages: Vec<String>,
    pub record: Record,
    pub links: Vec<Link>,
}

/// How well a text in `tag` serves a page in `wanted`: the language itself, a
/// region of it, the original, English, no language, then any.
pub(super) fn locale(tag: Option<&str>, wanted: &str, original: bool) -> u8 {
    let base = |t: &str| t.split('-').next().unwrap_or_default().to_owned();
    match tag {
        Some(tag) if tag == wanted => 0,
        Some(tag) if base(tag) == base(wanted) => 1,
        _ if original => 2,
        Some(tag) if base(tag) == "en" => 3,
        None => 4,
        _ => 5,
    }
}

/// How well a text suits a reader, best first: in the language asked for, in
/// English, in one that nobody states, in the original language. Any other is
/// no use to them.
fn suits(tag: Option<&str>, text: &str, wanted: &str, original: Option<&str>) -> Option<u8> {
    // Languages in another script than the Latin one.
    const OTHER: &[&str] = &[
        "ar", "be", "bg", "bn", "el", "fa", "he", "hi", "hy", "ja", "ka", "kk", "kn", "ko", "mk",
        "ml", "mr", "ne", "pa", "ru", "sr", "ta", "te", "th", "uk", "ur", "zh",
    ];
    let base = |tag: &str| tag.split('-').next().unwrap_or_default().to_owned();
    match locale(tag, wanted, false) {
        4 => {
            let letters = text.chars().filter(|c| c.is_alphabetic());
            let (latin, other): (Vec<_>, Vec<_>) = letters.partition(|c| *c < '\u{370}');
            let read = [Some(wanted), original]
                .into_iter()
                .flatten()
                .any(|tag| OTHER.contains(&&base(tag)[..]));
            (read || other.len() <= latin.len()).then_some(4)
        }
        5 => (tag.map(base) == original.map(base)).then_some(5),
        rank => Some(rank),
    }
}

fn trust(provider: &str) -> usize {
    TRUST
        .iter()
        .position(|p| *p == provider)
        .unwrap_or(TRUST.len())
}

/// The kind of the API for a kind of `items`.
/// One recommendation for each item, with what each provider said of it. The
/// link of the most trusted provider stands for them.
fn fold_recommendations(links: &mut Vec<Link>) {
    let mut kept: Vec<Link> = Vec::with_capacity(links.len());
    let mut seen = HashMap::<Uuid, usize>::new();
    for link in links.drain(..) {
        let (true, Some(entity), Some(provider), Some(target)) = (
            link.relation == "recommendation",
            link.entity_id,
            link.source.clone(),
            link.target.clone(),
        ) else {
            kept.push(link);
            continue;
        };
        let evidence = RecommendationSource {
            provider,
            target,
            rank: link
                .position
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or_default(),
            score: link.score,
        };
        match seen.get(&entity) {
            None => {
                seen.insert(entity, kept.len());
                let mut link = link;
                link.recommendation_sources.push(evidence);
                kept.push(link);
            }
            Some(&at) => {
                let mut sources = std::mem::take(&mut kept[at].recommendation_sources);
                sources.push(evidence);
                if trust(&sources[sources.len() - 1].provider)
                    < trust(kept[at].source.as_deref().unwrap_or_default())
                {
                    kept[at] = link;
                }
                kept[at].recommendation_sources = sources;
            }
        }
    }
    *links = kept;
}

fn api_kind<'a>(kind: &'a str, anime: bool, role: Option<&str>) -> &'a str {
    match (kind, anime) {
        ("show", false) => "tv",
        ("show", true) => "anime",
        ("season", true) => "anime_season",
        ("episode", true) => "anime_episode",
        ("album", _) => "release_group",
        ("song", _) => "recording",
        ("company", _) if role == Some("network") => "network",
        _ => kind,
    }
}

fn claims<'a>(rows: impl Iterator<Item = (&'a str, &'a str)>) -> Claims {
    let mut ids = Claims::new();
    for (provider, value) in rows {
        let provider = match provider {
            // Only this service uses these.
            "show" | "season" | "name" | "tmdb_watch" => continue,
            "tmdb_network" => "tmdb",
            other => other,
        };
        ids.entry(provider.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    ids
}

#[derive(Deserialize)]
struct Head {
    id: i32,
    uuid: Uuid,
    kind: String,
    title: String,
    sort_title: Option<String>,
    disambiguation: Option<String>,
    date: Option<String>,
    popularity: Option<f32>,
    revision: i64,
    musicbrainz: bool,
    anime: bool,
    runtime: Option<i32>,
    budget: Option<i64>,
    revenue: Option<i64>,
    status: Option<String>,
    original_language: Option<String>,
    adult: Option<bool>,
    animation: Option<bool>,
    format: Option<String>,
    in_production: Option<bool>,
    last_date: Option<String>,
    season_count: Option<i32>,
    episode_count: Option<i32>,
    air_days: Option<Vec<String>>,
    air_time: Option<String>,
    timezone: Option<String>,
    web_channel: Option<String>,
    channel_country: Option<String>,
    previous_episode: Option<ScheduledEpisode>,
    next_episode: Option<ScheduledEpisode>,
    number: Option<i32>,
    season_number: Option<i32>,
    show_id: Option<i32>,
    production_code: Option<String>,
    episode_type: Option<String>,
    gender: Option<String>,
    department: Option<String>,
    died: Option<String>,
    birth_place: Option<String>,
    artist_type: Option<String>,
    area: Option<String>,
    country: Option<String>,
    ended: Option<bool>,
    end_date: Option<String>,
    album_type: Option<String>,
    release_kind: Option<String>,
    other_types: Vec<String>,
    release_status: Option<String>,
    script: Option<String>,
    barcode: Option<String>,
    length_ms: Option<i32>,
    is_video: Option<bool>,
    isrcs: Option<Vec<String>>,
    work_type: Option<String>,
    iswcs: Option<Vec<String>>,
    work_languages: Vec<String>,
    book_format: Option<String>,
    book_edition: Option<String>,
    countries: Vec<String>,
    languages: Vec<String>,
    listed: bool,
    filling: bool,
}

/// The last and the next episode of a show. It reads every episode.
const AIRED: &str = "
-- Worked out on every read: a stored copy is out of date the day after.
LEFT JOIN LATERAL (
  SELECT (array_agg(one ORDER BY day DESC,season DESC,number DESC)
            FILTER (WHERE day<=current_date))[1] AS previous_episode,
         (array_agg(one ORDER BY day,season,number)
            FILTER (WHERE day>current_date))[1] AS next_episode
  FROM (
    SELECT known.day,s.number AS season,e.number,json_build_object(
      'season',s.number,'number',e.number,'title',x.title,'date',x.date,
      -- The show's hour in its own time zone, on the day of the episode.
      'airstamp',coalesce(e.airs_at,
        CASE WHEN sh.air_time ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'
          THEN (known.day+sh.air_time::time) AT TIME ZONE sh.timezone END)) AS one
    FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items x ON x.id=e.item_id
    -- A date may name no day, such as one with a month of zero.
    CROSS JOIN LATERAL (SELECT CASE WHEN length(x.date)=10
      AND pg_input_is_valid(x.date,'date') THEN x.date::date END AS day) known
    WHERE s.show_id=sh.item_id AND s.number>0 AND known.day IS NOT NULL
  ) listed
) aired ON true";
const NOT_AIRED: &str = "
LEFT JOIN LATERAL (SELECT NULL::json AS previous_episode,NULL::json AS next_episode) aired ON true";

const HEADS: &str = concat!(
    "
SELECT i.id,i.uuid,i.kind::text AS kind,i.title,i.sort_title,i.disambiguation,i.date,i.popularity,
  (extract(epoch from i.changed_at)*1000000)::bigint AS revision,
  mr.item_id IS NOT NULL AS musicbrainz,
  coalesce(sh.anime,psh.anime,esh.anime,false) AS anime,
  coalesce(m.runtime_minutes,sh.runtime_minutes,e.runtime_minutes) AS runtime,m.budget,m.revenue,
  status.name AS status,language.code AS original_language,m.adult,m.animation,
  format.name AS format,sh.in_production,sh.last_date,sh.season_count,
  coalesce(sh.episode_count,se.episode_count) AS episode_count,sh.air_days,sh.air_time,sh.timezone,
  sh.web_channel,sh.channel_country,
  aired.previous_episode,aired.next_episode,
  coalesce(se.number,e.number) AS number,es.number AS season_number,
  coalesce(se.show_id,es.show_id) AS show_id,e.production_code,etype.name AS episode_type,
  gender.name AS gender,department.name AS department,p.died,p.birth_place,
  atype.name AS artist_type,area.title AS area,country.code AS country,a.ended,a.end_date,
  coalesce(ptype.name,CASE WHEN i.kind::text='album' THEN ",
    derived_kind!(),
    " END) AS album_type,
  coalesce(rtype.name,gtype.name,CASE WHEN i.kind::text='release' THEN ",
    derived_kind!(),
    " END) AS release_kind,
  ARRAY(SELECT t.name FROM unnest(al.other_type_ids) WITH ORDINALITY o(id,n)
        JOIN terms t ON t.id=o.id ORDER BY o.n) AS other_types,
  rstatus.name AS release_status,script.name AS script,r.barcode,
  so.length_ms,so.is_video,so.isrcs,wtype.name AS work_type,w.iswcs,
  ARRAY(SELECT t.name FROM unnest(w.language_ids) WITH ORDINALITY o(id,n)
        JOIN terms t ON t.id=o.id ORDER BY o.n) AS work_languages,
  b.format AS book_format,b.edition AS book_edition,
  ARRAY(SELECT t.code FROM unnest(coalesce(m.country_ids,sh.country_ids)) WITH ORDINALITY o(id,n)
        JOIN terms t ON t.id=o.id ORDER BY o.n) AS countries,
  ARRAY(SELECT t.code FROM unnest(coalesce(m.language_ids,sh.language_ids)) WITH ORDINALITY o(id,n)
        JOIN terms t ON t.id=o.id ORDER BY o.n) AS languages,
  (i.kind::text NOT IN ('season','episode','collection') AND mr.item_id IS NULL
    AND NOT EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
    crate::sources::has_answer!("s"),
    ")) AS listed,
  (sh.item_id IS NOT NULL AND EXISTS(SELECT FROM seasons n JOIN sources s ON s.item_id=n.item_id
    WHERE n.show_id=i.id AND s.section IN ('season','anime_season')
      AND s.state IN ('waiting','running') AND s.checked_at IS NULL)) AS filling
FROM items i
LEFT JOIN musicbrainz_records mr ON mr.item_id=i.id
LEFT JOIN movies m ON m.item_id=i.id
LEFT JOIN shows sh ON sh.item_id=i.id
LEFT JOIN seasons se ON se.item_id=i.id
LEFT JOIN shows psh ON psh.item_id=se.show_id
LEFT JOIN episodes e ON e.item_id=i.id
LEFT JOIN seasons es ON es.item_id=e.season_id
LEFT JOIN shows esh ON esh.item_id=es.show_id
LEFT JOIN people p ON p.item_id=i.id
LEFT JOIN artists a ON a.item_id=i.id
LEFT JOIN items area ON area.id=a.area_id
LEFT JOIN albums al ON al.item_id=i.id
LEFT JOIN releases r ON r.item_id=i.id
LEFT JOIN songs so ON so.item_id=i.id
LEFT JOIN works w ON w.item_id=i.id
LEFT JOIN books b ON b.item_id=i.id
{aired}
LEFT JOIN terms status ON status.id=coalesce(m.status_id,sh.status_id)
LEFT JOIN terms language
  ON language.id=coalesce(m.language_id,sh.language_id,psh.language_id,esh.language_id,
    r.language_id,b.language_id)
LEFT JOIN terms format ON format.id=sh.format_id
LEFT JOIN terms etype ON etype.id=e.type_id
LEFT JOIN terms gender ON gender.id=coalesce(p.gender_id,a.gender_id)
LEFT JOIN terms department ON department.id=p.department_id
LEFT JOIN terms atype ON atype.id=a.type_id
LEFT JOIN terms country ON country.id=coalesce(a.country_id,r.country_id)
LEFT JOIN terms ptype ON ptype.id=al.type_id
LEFT JOIN terms rtype ON rtype.id=r.type_id
LEFT JOIN albums ga ON ga.item_id=r.album_id
LEFT JOIN terms gtype ON gtype.id=ga.type_id
LEFT JOIN terms rstatus ON rstatus.id=r.status_id
LEFT JOIN terms script ON script.id=r.script_id
LEFT JOIN terms wtype ON wtype.id=w.type_id
WHERE i.id=ANY($1)"
);

#[derive(Deserialize)]
struct Title {
    item_id: i32,
    language: Option<String>,
    r#type: String,
    title: String,
    provider: String,
    /// On the main title of a release from a shop: the date that the shop gave.
    begin_date: Option<String>,
}

#[derive(Deserialize)]
struct Text {
    item_id: i32,
    language: Option<String>,
    r#type: String,
    text: String,
    provider: String,
}

#[derive(Deserialize)]
struct Score {
    item_id: i32,
    provider: String,
    site: String,
    value: f32,
    scale: f32,
    votes: Option<i32>,
}

#[derive(Deserialize)]
struct Picture {
    item_id: i32,
    provider: String,
    r#type: String,
    url: String,
    thumbnail_url: Option<String>,
    language: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    likes: Option<i32>,
    votes: Option<i32>,
    score: Option<f64>,
}

#[derive(Deserialize)]
struct Offer {
    item_id: i32,
    region: String,
    r#type: String,
    service: String,
    name: String,
    url: Option<String>,
    logo: Option<String>,
}

/// One entry of a list of an item: what it points to and how.
#[derive(FromRow)]
struct Edge {
    item_id: i32,
    other_id: i32,
    relation: String,
    provider: Option<String>,
    position: Option<i32>,
    score: Option<f32>,
    role: Option<String>,
    character: Option<String>,
    medium: Option<i32>,
    track_number: Option<String>,
    duration_ms: Option<i32>,
    title: Option<String>,
}

/// Every list that points from an item to another one, in one statement.
const EDGES: &str = "
WITH wanted AS (SELECT unnest($1::int[]) AS id),
-- The entries whose releases make a discography.
shelved AS (
  SELECT id FROM wanted w WHERE NOT EXISTS (SELECT FROM items i
    WHERE i.id=w.id AND i.uuid=ANY($3))),
crowded AS MATERIALIZED (
  SELECT id FROM shelved w WHERE (SELECT count(*) FROM (
    SELECT FROM artist_credit_names n JOIN albums a USING(artist_credit_id)
    WHERE n.artist_id=w.id LIMIT 20000) x)=20000),
edges AS (
  SELECT c.item_id,c.person_id AS other_id,
    CASE WHEN j.code='creator' THEN 'creator' WHEN j.code<>'actor' THEN 'crew'
         WHEN c.guest THEN 'guest_stars' ELSE 'cast' END AS relation,
    c.provider,c.position,NULL::real AS score,CASE WHEN j.code<>'actor' THEN j.name END AS role,
    coalesce(c.character,CASE WHEN c.provider='tmdb' THEN (SELECT m.character FROM credits m
      WHERE m.item_id=c.item_id AND m.person_id=c.person_id AND m.job_id=c.job_id
      AND m.provider='tvmaze' AND m.character IS NOT NULL LIMIT 1) END) AS character,NULL::int AS medium,NULL::text AS track_number,NULL::int AS duration_ms,
    NULL::text AS title
  FROM credits c JOIN terms j ON j.id=c.job_id WHERE c.item_id=ANY($1)
    AND NOT (c.provider='tvmaze' AND EXISTS (SELECT FROM credits t WHERE t.item_id=c.item_id
      AND t.person_id=c.person_id AND t.job_id=c.job_id AND t.provider='tmdb'))
  UNION ALL
  SELECT c.person_id,c.item_id,'filmography',c.provider,c.position,NULL,
    CASE WHEN j.code<>'actor' THEN j.name END,
    coalesce(c.character,CASE WHEN c.provider='tmdb' THEN (SELECT m.character FROM credits m
      WHERE m.item_id=c.item_id AND m.person_id=c.person_id AND m.job_id=c.job_id
      AND m.provider='tvmaze' AND m.character IS NOT NULL LIMIT 1) END),NULL,NULL,NULL,NULL
  FROM credits c JOIN terms j ON j.id=c.job_id WHERE c.person_id=ANY($1)
    AND NOT (c.provider='tvmaze' AND EXISTS (SELECT FROM credits t WHERE t.item_id=c.item_id
      AND t.person_id=c.person_id AND t.job_id=c.job_id AND t.provider='tmdb'))
  UNION ALL
  SELECT item_id,company_id,role,provider,position,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM item_companies WHERE item_id=ANY($1)
  UNION ALL
  -- A movie is named by its collection.
  SELECT other_id,item_id,'collection',provider,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM relations WHERE other_id=ANY($1) AND type='member'
  UNION ALL
  SELECT item_id,other_id,CASE WHEN type LIKE 'related:%' THEN 'related_anime' ELSE type END,
    provider,position,score,CASE WHEN type LIKE 'related:%' THEN substr(type,9) END,
    NULL,NULL,NULL,CASE WHEN type='store_track' THEN
      (SELECT nullif(s.length_ms,-1) FROM songs s WHERE s.item_id=other_id) END,NULL
  FROM relations WHERE item_id=ANY($1)
  UNION ALL
  -- What MusicBrainz relates stays in its own table, read from both ends.
  SELECT k.id,found.other_id,found.relation,'musicbrainz',found.position,NULL,found.role,
    NULL,NULL,NULL,NULL,NULL
  FROM wanted k JOIN LATERAL (
    SELECT x.other_id,x.position,y.name AS role,
      CASE o.kind::text WHEN 'song' THEN 'recording' ELSE o.kind::text END AS relation
    FROM (
      SELECT to_id AS other_id,type_id,from_position AS position FROM links
        WHERE from_id=k.id AND from_position IS NOT NULL
      UNION ALL
      SELECT from_id,type_id,to_position FROM links
        WHERE to_id=k.id AND to_position IS NOT NULL
    ) x
    JOIN link_types y ON y.id=x.type_id
    JOIN items o ON o.id=x.other_id AND o.kind::text IN ('artist','work','song','event')
    ORDER BY x.position,x.other_id LIMIT $2
  ) found ON true
  UNION ALL
  SELECT show_id,item_id,'season',NULL,number,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM seasons WHERE show_id=ANY($1)
  UNION ALL
  SELECT season_id,item_id,'episode',NULL,number,NULL,NULL,NULL,NULL,NULL,
    runtime_minutes*60000,NULL
  FROM episodes WHERE season_id=ANY($1)
  UNION ALL
  -- A mapped season lists the episodes that TheXEM places in it, with the
  -- season and number that their provider has for them.
  SELECT m.item_id,e.item_id,'mapped_episode',NULL,n.number::int,e.number::real,NULL,NULL,
    o.number,NULL,e.runtime_minutes*60000,NULL
  FROM seasons m JOIN seasons o ON o.show_id=m.show_id AND o.number>=0
  JOIN episodes e ON e.season_id=o.item_id
  JOIN episode_numbers n ON n.episode_id=e.item_id AND n.provider='thexem'
    AND n.ordering='thexem' AND n.season=-m.number
  WHERE m.item_id=ANY($1) AND m.number<0
  UNION ALL
  -- A season with no episodes of its own lists those of season 1 numbered for it.
  SELECT m.item_id,e.item_id,'episode',NULL,n.number::int,NULL,NULL,NULL,NULL,NULL,
    e.runtime_minutes*60000,NULL
  FROM seasons m JOIN seasons o ON o.show_id=m.show_id AND o.number=1
  JOIN episodes e ON e.season_id=o.item_id
  JOIN episode_numbers n ON n.episode_id=e.item_id AND n.provider='anime_lists'
    AND n.season=m.number
  WHERE m.item_id=ANY($1) AND m.number>1
    AND NOT EXISTS (SELECT FROM episodes own WHERE own.season_id=m.item_id)
  UNION ALL
  SELECT s.show_id,e.item_id,'placement',NULL,e.number,NULL,NULL,NULL,s.number,NULL,NULL,NULL
  FROM seasons s JOIN episodes e ON e.season_id=s.item_id
  WHERE s.show_id=ANY($1)
    AND EXISTS (SELECT FROM episode_numbers n WHERE n.episode_id=e.item_id)
  UNION ALL
  SELECT k.id,n.artist_id,'artist_credit',NULL,n.position::int,NULL,NULL,NULL,NULL,NULL,NULL,n.name
  FROM wanted k
  JOIN LATERAL (
    SELECT artist_credit_id FROM albums WHERE item_id=k.id
    UNION ALL SELECT artist_credit_id FROM releases WHERE item_id=k.id
    UNION ALL SELECT artist_credit_id FROM songs WHERE item_id=k.id
  ) own ON true
  JOIN artist_credit_names n ON n.artist_credit_id=own.artist_credit_id
  UNION ALL
  SELECT k.id,found.item_id,'release_group',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM shelved k JOIN LATERAL (
    SELECT a.item_id FROM artist_credit_names n JOIN albums a USING(artist_credit_id)
      JOIN items i ON i.id=a.item_id
    WHERE n.artist_id=k.id ORDER BY i.date DESC NULLS LAST,i.uuid LIMIT $2
  ) found ON true WHERE k.id<>ALL(ARRAY(SELECT id FROM crowded))
  UNION ALL
  -- The hundreds of thousands of a compiler are walked by date, not sorted.
  SELECT k.id,found.id,'release_group',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM crowded k JOIN LATERAL (
    SELECT i.id FROM items i WHERE i.kind='album' AND (
      SELECT true FROM albums a JOIN artist_credit_names n USING(artist_credit_id)
      WHERE a.item_id=i.id AND n.artist_id=k.id LIMIT 1)
    ORDER BY i.date DESC NULLS LAST,i.uuid LIMIT least($2,48)
  ) found ON true
  UNION ALL
  -- A release that only a store knows belongs to no release group.
  SELECT k.id,found.item_id,'release',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM shelved k JOIN artists ar ON ar.item_id=k.id JOIN LATERAL (
    SELECT r.item_id FROM artist_credit_names n JOIN releases r USING(artist_credit_id)
    WHERE n.artist_id=k.id AND r.album_id IS NULL ORDER BY r.item_id LIMIT $2
  ) found ON true
  UNION ALL
  SELECT album_id,item_id,'release',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM releases WHERE album_id=ANY($1)
  UNION ALL
  SELECT item_id,album_id,'release_group',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM releases WHERE item_id=ANY($1) AND album_id IS NOT NULL
  UNION ALL
  SELECT t.release_id,t.song_id,'track',NULL,t.position::int,NULL,NULL,NULL,d.position::int,
    t.number,nullif(coalesce(t.length_ms,s.length_ms),-1),t.title
  FROM tracks t JOIN discs d ON d.id=t.disc_id JOIN songs s ON s.item_id=t.song_id
  WHERE t.release_id=ANY($1)
  UNION ALL
  SELECT k.id,found.release_id,'release',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
  FROM wanted k JOIN LATERAL (
    SELECT DISTINCT release_id FROM tracks WHERE song_id=k.id ORDER BY release_id LIMIT $2
  ) found ON true
  UNION ALL
  SELECT release_id,label_id,'label',NULL,position::int,NULL,NULL,NULL,NULL,catalog_number,NULL,NULL
  FROM release_labels WHERE release_id=ANY($1) AND label_id IS NOT NULL
)
SELECT * FROM edges
ORDER BY item_id,relation,medium,position,other_id,provider,role,character,title,track_number";

/// What a link shows of the item it points to.
#[derive(FromRow, Hash)]
struct Target {
    id: i32,
    uuid: Uuid,
    kind: String,
    anime: bool,
    title: String,
    date: Option<String>,
    image_provider: Option<String>,
    url: Option<String>,
    thumbnail_url: Option<String>,
    likes: Option<i32>,
    providers: Vec<String>,
    values: Vec<String>,
    disambiguation: Option<String>,
    /// Album, single or EP.
    release_type: Option<String>,
    /// The titles that shops give a release that MusicBrainz names.
    shop_titles: Vec<String>,
    musicbrainz: bool,
}

impl Target {
    /// Its title as its own record says it.
    fn named(mut self) -> Self {
        self.title = super::edition_title::with_edition(
            std::mem::take(&mut self.title),
            self.disambiguation.as_deref(),
            self.shop_titles.iter().map(String::as_str),
        );
        self
    }

    fn face(&self) -> u64 {
        let mut hash = std::hash::DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish()
    }

    fn ids(&self) -> Claims {
        let mut ids = claims(
            self.providers
                .iter()
                .map(String::as_str)
                .zip(self.values.iter().map(String::as_str)),
        );
        // A MusicBrainz record has its MBID, with or without a row for it.
        if self.musicbrainz {
            ids.entry("musicbrainz".into())
                .or_insert_with(|| self.uuid.to_string());
        }
        ids
    }
}

const TARGETS: &str = concat!(
    "
SELECT i.id,i.uuid,i.kind::text AS kind,
  coalesce(sh.anime,psh.anime,esh.anime,false) AS anime,
  coalesce((SELECT t.title FROM titles t JOIN terms l ON l.id=t.language_id
    WHERE t.item_id=i.id AND t.type IN ('main','translation')
      AND (l.code=$2 OR split_part(l.code,'-',1)=$3)
    ORDER BY l.code=$2 DESC,array_position($4,t.provider),t.position LIMIT 1),i.title) AS title,
  i.date,a.provider AS image_provider,a.url,a.thumbnail_url,a.likes,
  ARRAY(SELECT x.provider FROM external_ids x WHERE x.item_id=i.id
    ORDER BY x.provider,x.value) AS providers,
  ARRAY(SELECT x.value FROM external_ids x WHERE x.item_id=i.id
    ORDER BY x.provider,x.value) AS values,
  i.disambiguation,
  coalesce((SELECT t.name FROM terms t WHERE t.id=coalesce(
    (SELECT type_id FROM albums WHERE item_id=i.id),
    (SELECT type_id FROM releases WHERE item_id=i.id))),
    CASE WHEN i.kind::text IN ('album','release') THEN ",
    derived_kind!(),
    " END) AS release_type,
  ARRAY(SELECT t.title FROM titles t WHERE i.kind='release' AND t.item_id=i.id
    AND t.type='main' AND t.provider<>'musicbrainz'
    AND EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)
    ORDER BY array_position($4,t.provider),t.position) AS shop_titles,
  EXISTS(SELECT FROM musicbrainz_records m WHERE m.item_id=i.id) AS musicbrainz
FROM items i
LEFT JOIN artwork a ON a.id=i.image_id
LEFT JOIN shows sh ON sh.item_id=i.id
LEFT JOIN seasons se ON se.item_id=i.id LEFT JOIN shows psh ON psh.item_id=se.show_id
LEFT JOIN episodes e ON e.item_id=i.id LEFT JOIN seasons es ON es.item_id=e.season_id
LEFT JOIN shows esh ON esh.item_id=es.show_id
WHERE i.id=ANY($1)"
);

/// The scheme and value that name a target, preferring the provider of the link.
fn reference(target: &Target, kind: &str, provider: Option<&str>) -> Option<Reference> {
    let known = target.ids();
    // A MusicBrainz record is named by its MBID, whoever the link came from.
    let scheme = target
        .musicbrainz
        .then_some("musicbrainz")
        .into_iter()
        .chain(provider)
        .chain(["musicbrainz", "tmdb", "tvdb", "anidb"])
        .find(|p| known.contains_key(*p))
        .or_else(|| known.keys().next().map(String::as_str));
    let (scheme, value) = match scheme {
        Some(scheme) => (scheme.to_owned(), known[scheme].clone()),
        // A MusicBrainz record needs no row for its own ID.
        None if matches!(
            kind,
            "artist" | "release_group" | "release" | "recording" | "label" | "work"
        ) =>
        {
            ("musicbrainz".to_owned(), target.uuid.to_string())
        }
        // A provider can list seasons and episodes without IDs of their own.
        None if matches!(
            kind,
            "season" | "anime_season" | "episode" | "anime_episode"
        ) =>
        {
            ("heya".to_owned(), target.uuid.to_string())
        }
        None => return None,
    };
    Some(Reference {
        kind: kind.into(),
        scheme,
        value,
    })
}

fn group<T>(rows: Vec<T>, item: impl Fn(&T) -> i32) -> HashMap<i32, Vec<T>> {
    let mut grouped = HashMap::<i32, Vec<T>>::new();
    for row in rows {
        grouped.entry(item(&row)).or_default().push(row);
    }
    grouped
}

/// The rows of one part as a JSON array, for a statement that reads them all.
fn part(name: &str, sql: &str) -> String {
    format!("'{name}',(SELECT coalesce(json_agg(x),'[]') FROM ({sql}) x)")
}

/// For the artists asked about that have something from Last.fm: whether others
/// bear the name, and whether this one is by far the best known of them. Ten
/// times the listeners of the next and at least a thousand; where ListenBrainz
/// counts nobody of the name, ten times the release groups of the next.
const LASTFM: &str = "
SELECT json_build_array(i.id, o.others > 0,
    CASE WHEN o.listeners IS NULL AND l.listeners IS NULL THEN
        (SELECT count(*) FROM artist_credit_names c JOIN albums g
           ON g.artist_credit_id=c.artist_credit_id WHERE c.artist_id=i.id)
        >= 10 * greatest(1, (SELECT max(n) FROM (
             SELECT count(*) AS n FROM items j JOIN musicbrainz_records m ON m.item_id=j.id
             JOIN artist_credit_names c ON c.artist_id=j.id
             JOIN albums g ON g.artist_credit_id=c.artist_credit_id
             WHERE j.kind='artist' AND fold(j.title)=fold(i.title) AND j.id<>i.id
             GROUP BY j.id) namesakes))
    ELSE coalesce(l.listeners, 0) >= greatest(1000, 10 * coalesce(o.listeners, 0)) END) AS row
FROM items i
LEFT JOIN artist_listeners l ON l.artist_id=i.id
CROSS JOIN LATERAL (
    SELECT count(*) AS others, max(x.listeners) AS listeners
    FROM items j JOIN musicbrainz_records m ON m.item_id=j.id
    LEFT JOIN artist_listeners x ON x.artist_id=j.id
    WHERE j.kind='artist' AND fold(j.title)=fold(i.title) AND j.id<>i.id) o
WHERE i.id=ANY($1) AND i.kind='artist' AND (
    EXISTS (SELECT FROM descriptions d WHERE d.item_id=i.id AND d.provider='lastfm')
    OR EXISTS (SELECT FROM ratings r WHERE r.item_id=i.id AND r.provider='lastfm')
    OR EXISTS (SELECT FROM item_genres g WHERE g.item_id=i.id AND g.provider='lastfm'))";

/// Anybody can add a tag, and Last.fm has nothing else. They count when a list
/// that people look after has that genre, and take its name. One vote says
/// little of an item where others have many. TMDB joins genres of series, such
/// as 'Sci-Fi & Fantasy', and the parts come with the names used here.
const GENRES: &str = "SELECT json_build_array(item_id,type,name,provider,
   CASE WHEN provider='tmdb' AND type='genre' AND name LIKE '% & %' THEN (
     SELECT json_agg(coalesce(c.name,p.part) ORDER BY p.n)
     FROM unnest(string_to_array(known.name,' & ')) WITH ORDINALITY p(part,n)
     LEFT JOIN genre_names a ON a.type='genre' AND a.name=p.part
     LEFT JOIN genres c ON c.id=a.genre_id) END) AS row FROM (
   SELECT i.item_id,g.type,o.name,i.provider,i.votes,i.position,
     max(i.votes) OVER (PARTITION BY i.item_id,i.provider) AS most
   FROM item_genres i JOIN genres g ON g.id=i.genre_id
   LEFT JOIN word_genres w ON w.word_id=g.id AND (g.type='tag' OR i.provider='lastfm')
   JOIN genres o ON o.id=coalesce(w.genre_id,
     CASE WHEN g.type<>'tag' AND i.provider<>'lastfm' THEN g.id END)
   WHERE i.item_id=ANY($1)
 ) known WHERE votes IS NULL OR votes*10>=most
 ORDER BY item_id,votes DESC NULLS LAST,position,name";

type Genre = Row<GenreRow>;
/// The item, the type, the name, the provider and the parts of a joined name.
type GenreRow = (i32, String, String, String, Option<Vec<String>>);
type Namesake = Row<(i32, bool, bool)>;

/// Whether others bear the name of an artist, and whether Last.fm's page of it
/// is then somebody else's.
fn namesakes(found: Vec<Namesake>) -> HashMap<i32, (bool, bool)> {
    rows(found)
        .into_iter()
        .map(|(id, shared, owns)| (id, (shared, shared && !owns)))
        .collect()
}

/// Take the moods out of the genres of an item.
fn moods(found: &mut Vec<GenreRow>) -> Vec<String> {
    let mut moods = Vec::new();
    found.retain(|row| {
        let mood = row.1 == "mood";
        if mood && !moods.contains(&row.2) {
            moods.push(row.2.clone());
        }
        !mood
    });
    moods
}

/// The genres and the keywords of an item, each once. A joined genre goes when
/// another source has one of its parts, and otherwise gives way to its parts.
fn genre_lists(mut found: Vec<GenreRow>, passed_over: bool) -> (Vec<String>, Vec<String>) {
    moods(&mut found);
    let (mut genres, mut keywords) = (Vec::new(), Vec::new());
    let single: HashSet<String> = found
        .iter()
        .filter(|row| row.1 != "keyword" && row.4.is_none() && !(passed_over && row.3 == "lastfm"))
        .map(|row| row.2.to_lowercase())
        .collect();
    let names = found
        .into_iter()
        .flat_map(|(_, kind, name, provider, parts)| {
            let names = match parts {
                None => vec![name],
                Some(parts)
                    if parts
                        .iter()
                        .any(|part| single.contains(&part.to_lowercase())) =>
                {
                    Vec::new()
                }
                Some(parts) => parts,
            };
            names
                .into_iter()
                .map(move |name| (kind.clone(), name, provider.clone()))
        });
    for (genre_type, name, provider) in names {
        if provider == "lastfm" && passed_over {
            continue;
        }
        let list: &mut Vec<String> = if genre_type == "keyword" {
            &mut keywords
        } else {
            &mut genres
        };
        if !list.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
            list.push(name);
        }
    }
    (genres, keywords)
}

/// Those of these items that are songs a shop calls explicit.
pub(crate) async fn explicit(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT i.uuid FROM items i JOIN songs s ON s.item_id=i.id
         WHERE i.uuid=ANY($1) AND s.explicit='explicit' ORDER BY i.id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?)
}

/// Only the genres of many items, as their records have them. An unknown ID is
/// left out.
pub(crate) async fn genres(
    pool: &PgPool,
    ids: &[Uuid],
) -> Result<Vec<heya_metadata_api::ItemGenres>> {
    #[derive(serde::Deserialize)]
    struct Found {
        genres: Vec<Genre>,
        lastfm: Vec<Namesake>,
    }
    let items: Vec<(i32, Uuid)> =
        sqlx::query_as("SELECT id,uuid FROM items WHERE uuid=ANY($1) ORDER BY id")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    let sql = format!(
        "SELECT json_build_object({},{})",
        part("genres", GENRES),
        part("lastfm", LASTFM)
    );
    let sqlx::types::Json(found): sqlx::types::Json<Found> =
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(items.iter().map(|item| item.0).collect::<Vec<_>>())
            .fetch_one(pool)
            .await?;
    let mut genres = group(rows(found.genres), |r| r.0);
    let namesakes = namesakes(found.lastfm);
    Ok(items
        .into_iter()
        .map(|(id, uuid)| {
            let (_, passed_over) = namesakes.get(&id).copied().unwrap_or_default();
            heya_metadata_api::ItemGenres {
                id: uuid,
                genres: genre_lists(genres.remove(&id).unwrap_or_default(), passed_over).0,
            }
        })
        .collect())
}

/// What the top of a page shows of an item.
fn head_parts(aired: &str) -> Vec<String> {
    vec![
        part("heads", &HEADS.replace("{aired}", aired)),
        part(
            "external",
            "SELECT json_build_array(item_id,provider,value) AS row FROM external_ids
             WHERE item_id=ANY($1) ORDER BY item_id,provider,value",
        ),
        part(
            "titles",
            "SELECT t.item_id,l.code AS language,
               CASE WHEN t.type='search hint' AND EXISTS (SELECT FROM artist_credit_names n
                 WHERE n.artist_id=t.item_id AND n.name=t.title) THEN 'credited'
                 ELSE t.type END AS type,t.title,t.provider,t.begin_date FROM titles t
             LEFT JOIN terms l ON l.id=t.language_id WHERE t.item_id=ANY($1)
             ORDER BY t.item_id,t.position,t.id",
        ),
        part(
            "texts",
            "SELECT d.item_id,l.code AS language,d.type,d.text,d.provider FROM descriptions d
             LEFT JOIN terms l ON l.id=d.language_id WHERE d.item_id=ANY($1)
             ORDER BY d.item_id,d.id",
        ),
        part("lastfm", LASTFM),
        part(
            "scores",
            "SELECT item_id,provider,site,value,scale,votes FROM ratings WHERE item_id=ANY($1)
             ORDER BY item_id,provider,site",
        ),
        part(
            "pictures",
            "SELECT a.item_id,a.provider,a.type,a.url,a.thumbnail_url,l.code AS language,a.width,
               a.height,a.likes,a.votes,a.score::float8 AS score FROM artwork a LEFT JOIN terms l ON l.id=a.language_id
             WHERE a.item_id=ANY($1) ORDER BY a.item_id,a.type,a.position,a.id",
        ),
        part(
            "genres",
            GENRES,
        ),
    ]
}

/// Everything of an item but its links. One statement and so one trip: the
/// database can be far away, and a trip takes longer than any of these parts.
static FACTS: LazyLock<String> = LazyLock::new(|| {
    let mut parts = head_parts(AIRED);
    parts.extend([
        part(
            "websites",
            "SELECT json_build_array(item_id,type,url,provider) AS row FROM websites
             WHERE item_id=ANY($1) AND NOT ended ORDER BY item_id,type,url",
        ),
        part(
            "videos",
            "SELECT json_build_array(item_id,site,key,type,title,provider) AS row FROM videos
             WHERE item_id=ANY($1) ORDER BY item_id,position,key",
        ),
        part(
            "releases",
            "SELECT json_build_array(c.item_id,t.code,c.date,c.certification,f.code) AS row
             FROM country_releases c
             JOIN terms t ON t.id=c.country_id LEFT JOIN terms f ON f.id=c.format_id
             WHERE c.item_id=ANY($1) ORDER BY c.item_id,t.code,c.date",
        ),
        part(
            "offers",
            "SELECT o.item_id,t.code AS region,o.type,x.value AS service,i.title AS name,o.url,
               a.url AS logo
             FROM watch_offers o JOIN terms t ON t.id=o.country_id JOIN items i ON i.id=o.company_id
             JOIN external_ids x ON x.item_id=o.company_id AND x.provider='tmdb_watch'
             LEFT JOIN artwork a ON a.id=i.image_id
             WHERE o.item_id=ANY($1) ORDER BY o.item_id,t.code,o.type,o.position",
        ),
        // Of the episodes themselves and of the episodes of shows.
        part(
            "numbers",
            "SELECT json_build_array(n.episode_id,n.ordering,n.season,n.number,n.provider) AS row
             FROM episode_numbers n
             WHERE n.episode_id = ANY(ARRAY(
               SELECT unnest($1::int[])
               UNION SELECT e.item_id FROM seasons s JOIN episodes e ON e.season_id=s.item_id
                 WHERE s.show_id=ANY($1)
               UNION SELECT e.item_id FROM seasons m
                 JOIN seasons o ON o.show_id=m.show_id AND o.number>=0
                 JOIN episodes e ON e.season_id=o.item_id
                 WHERE m.item_id=ANY($1) AND m.number<0))
             ORDER BY n.episode_id,n.ordering,n.season,n.number",
        ),
    ]);
    format!("SELECT json_build_object({})", parts.join(","))
});

/// Only the top. A record that nobody opened lies on the disk, and each block
/// that is not read saves time.
static TOP: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_build_object({})",
        head_parts(NOT_AIRED).join(",")
    )
});

/// A row of a part that has no names for its columns.
#[derive(Deserialize)]
struct Row<T> {
    row: T,
}

#[derive(Deserialize)]
struct Facts {
    heads: Vec<Head>,
    external: Vec<Row<(i32, String, String)>>,
    titles: Vec<Title>,
    texts: Vec<Text>,
    scores: Vec<Score>,
    pictures: Vec<Picture>,
    genres: Vec<Genre>,
    #[serde(default)]
    websites: Vec<Row<(i32, String, String, String)>>,
    #[serde(default)]
    videos: Vec<Row<(i32, String, String, String, Option<String>, String)>>,
    #[serde(default)]
    releases: Vec<Row<(i32, String, Option<String>, Option<String>, Option<String>)>>,
    #[serde(default)]
    offers: Vec<Offer>,
    #[serde(default)]
    numbers: Vec<Row<(i32, String, i32, String, String)>>,
    lastfm: Vec<Row<(i32, bool, bool)>>,
}

fn rows<T>(part: Vec<Row<T>>) -> Vec<T> {
    part.into_iter().map(|r| r.row).collect()
}

/// Records read lately, the newest first, while their item stays the same.
static RECENT: LazyLock<Mutex<VecDeque<Recent>>> = LazyLock::new(Mutex::default);
/// Links in all of them together.
const RECENT_LINKS: usize = 100_000;
const RECENT_FOR: Duration = Duration::from_secs(300);

struct Recent {
    language: String,
    read: Instant,
    found: Arc<Stored>,
}

/// The record of an item that is at `revision`. A list that is read page by
/// page, or one relation after another, is loaded once.
pub(crate) async fn recent(
    pool: &PgPool,
    item: i32,
    revision: i64,
    language: &str,
) -> Result<Option<Arc<Stored>>> {
    let lock = || RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    {
        let mut kept = lock();
        kept.retain(|r| r.read.elapsed() < RECENT_FOR);
        if let Some(r) = kept.iter().find(|r| {
            r.found.item_id == item && r.found.revision == revision && r.language == language
        }) {
            return Ok(Some(r.found.clone()));
        }
    }
    let Some(found) = records(pool, &[item], language).await?.pop().map(Arc::new) else {
        return Ok(None);
    };
    let mut kept = lock();
    kept.retain(|r| r.found.item_id != item || r.language != language);
    kept.push_front(Recent {
        language: language.to_owned(),
        read: Instant::now(),
        found: found.clone(),
    });
    // Even a record without links takes some room.
    let mut room = RECENT_LINKS;
    kept.retain(|r| {
        let size = r.found.links.len() + 50;
        let fits = size <= room;
        room = room.saturating_sub(size);
        fits
    });
    Ok(Some(found))
}

async fn targets(pool: &PgPool, ids: &[i32], language: &str) -> Result<HashMap<i32, Target>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(sqlx::query_as::<_, Target>(TARGETS)
        .bind(ids)
        .bind(language)
        .bind(language.split('-').next().unwrap_or_default())
        .bind(TRUST)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|t| (t.id, t.named()))
        .collect())
}

/// What links show of an item, as a number that changes with it.
pub(super) type Faces = HashMap<Uuid, u64>;

/// What links show of these items now.
pub(super) async fn faces(pool: &PgPool, ids: &[i32], language: &str) -> Result<Faces> {
    let found = targets(pool, ids, language).await?;
    Ok(found.values().map(|t| (t.uuid, t.face())).collect())
}

/// The records of these items in one language, in the order asked. Unknown
/// items are left out.
pub(crate) async fn records(pool: &PgPool, items: &[i32], language: &str) -> Result<Vec<Stored>> {
    read(pool, items, language, None, Depth::Whole).await
}

/// How much of a record is read.
#[derive(Clone, Copy, PartialEq)]
enum Depth {
    Whole,
    /// Without links and what is worked out from them, and with the first
    /// picture of each kind.
    Top,
}

/// The top of a record: what a page shows first.
pub(super) async fn top(pool: &PgPool, item: i32, language: &str) -> Result<Option<Stored>> {
    Ok(read(pool, &[item], language, None, Depth::Top).await?.pop())
}

/// The same, with what the links in them show of the items they point to.
pub(super) async fn records_and_faces(
    pool: &PgPool,
    items: &[i32],
    language: &str,
) -> Result<(Vec<Stored>, Faces)> {
    let mut faces = Faces::new();
    let records = read(pool, items, language, Some(&mut faces), Depth::Whole).await?;
    Ok((records, faces))
}

async fn read(
    pool: &PgPool,
    items: &[i32],
    language: &str,
    faces: Option<&mut Faces>,
    depth: Depth,
) -> Result<Vec<Stored>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let statement = match depth {
        Depth::Whole => FACTS.as_str(),
        Depth::Top => TOP.as_str(),
    };
    let facts = sqlx::query_scalar::<_, Json<Facts>>(AssertSqlSafe(statement))
        .bind(items)
        .fetch_one(pool);
    let edges = async {
        if depth == Depth::Top {
            return Ok(Vec::new());
        }
        sqlx::query_as::<_, Edge>(EDGES)
            .bind(items)
            .bind(LISTED)
            .bind(&super::music::SPECIAL_PURPOSE[..])
            .fetch_all(pool)
            .await
    };
    let (Json(facts), edges) = tokio::try_join!(facts, edges)?;
    let Facts {
        heads,
        titles,
        texts,
        scores,
        pictures,
        offers,
        ..
    } = facts;
    let (external, genres, websites, videos) = (
        rows(facts.external),
        rows(facts.genres),
        rows(facts.websites),
        rows(facts.videos),
    );
    let (releases, numbers) = (rows(facts.releases), rows(facts.numbers));

    // Targets of links, and the shows that seasons and episodes belong to.
    let pointed: Vec<i32> = edges
        .iter()
        .map(|e| e.other_id)
        .chain(heads.iter().filter_map(|h| h.show_id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let targets = targets(pool, &pointed, language).await?;
    // What shops say of the words: of each song, and of the tracks of a shop's
    // release, which say more of that release.
    let marked: Vec<(Option<i32>, i32, String)> = sqlx::query_as(
        "SELECT NULL::int,item_id,explicit::text FROM songs
         WHERE item_id=ANY($1) AND explicit IS NOT NULL
         UNION ALL
         SELECT item_id,other_id,explicit::text FROM relations
         WHERE item_id=ANY($2) AND type='store_track' AND explicit IS NOT NULL",
    )
    .bind(
        pointed
            .iter()
            .copied()
            .chain(heads.iter().map(|h| h.id))
            .collect::<Vec<_>>(),
    )
    .bind(heads.iter().map(|h| h.id).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    let marks: HashMap<(Option<i32>, i32), Explicit> = marked
        .into_iter()
        .filter_map(|(release, song, mark)| Some(((release, song), Explicit::named(&mark)?)))
        .collect();
    if let Some(faces) = faces {
        faces.extend(targets.values().map(|target| (target.uuid, target.face())));
    }

    let external = group(external, |r| r.0);
    let mut titles = group(titles, |r| r.item_id);
    let mut texts = group(texts, |r| r.item_id);
    let mut scores = group(scores, |r| r.item_id);
    let mut pictures = group(pictures, |r| r.item_id);
    let mut genres = group(genres, |r| r.0);
    let mut websites = group(websites, |r| r.0);
    let mut videos = group(videos, |r| r.0);
    let mut releases = group(releases, |r| r.0);
    let mut offers = group(offers, |r| r.item_id);
    let songs: Vec<_> = heads
        .iter()
        .filter(|h| h.kind == "song")
        .map(|h| h.id)
        .collect();
    let mut lyrics = super::more::lrclib::index(pool, &songs).await?;
    let numbers = group(numbers, |r| r.0);
    // Artists whose name others bear: whether Last.fm's page of it is theirs.
    let namesakes = namesakes(facts.lastfm);
    let mut edges = group(edges, |e| e.item_id);
    let placements = |episode: i32| -> Vec<Placement> {
        let mut found = BTreeMap::<&str, Placement>::new();
        for (_, ordering, season, number, _) in numbers.get(&episode).into_iter().flatten() {
            let (scheme, absolute) = match ordering.strip_suffix(" absolute") {
                Some(scheme) => (scheme, true),
                None => (ordering.as_str(), false),
            };
            let place = found.entry(scheme).or_insert_with(|| Placement {
                scheme: scheme.into(),
                season: *season,
                episode: String::new(),
                absolute: None,
            });
            if absolute {
                place.absolute = Some(number.clone());
            } else {
                place.season = *season;
                place.episode.clone_from(number);
            }
        }
        found.into_values().collect()
    };

    // Where TheXEM's order shows an episode.
    let shown: HashMap<i32, order::Slot> = numbers
        .values()
        .flatten()
        .filter(|n| n.4 == "thexem" && n.1 == "thexem")
        .filter_map(|n| Some((n.0, (n.2, n.3.parse().ok()?))))
        .collect();

    let mut built = HashMap::new();
    for head in heads {
        let id = head.id;
        let names = titles.remove(&id).unwrap_or_default();
        let described = texts.remove(&id).unwrap_or_default();
        let (shared, passed_over) = namesakes.get(&id).copied().unwrap_or_default();

        let original = names.iter().find(|t| t.r#type == "original");
        let best = names
            .iter()
            .filter(|t| matches!(t.r#type.as_str(), "main" | "translation" | "original"))
            .map(|t| {
                let rank = locale(t.language.as_deref(), language, t.r#type == "original");
                (rank, trust(&t.provider), t)
            })
            .min_by_key(|t| (t.0, t.1));
        // `items.title` stands for the English name.
        let mut title = match best {
            Some((rank, _, found)) if rank <= 2 => found.title.clone(),
            _ => head.title.clone(),
        };
        // Where MusicBrainz names a release, what its shops say of the edition
        // and, without a date of its own, of the date still holds.
        let mut shop_date = None;
        if head.kind == "release" && head.musicbrainz {
            let mut shops: Vec<&Title> = names
                .iter()
                .filter(|t| t.r#type == "main" && t.provider != "musicbrainz")
                .collect();
            shops.sort_by_key(|t| trust(&t.provider));
            title = super::edition_title::with_edition(
                title,
                head.disambiguation.as_deref(),
                shops.iter().map(|t| t.title.as_str()),
            );
            shop_date = shops.iter().find_map(|t| t.begin_date.clone());
        }
        let text = |types: &[&str]| {
            described
                .iter()
                .filter(|d| types.contains(&d.r#type.as_str()))
                // Last.fm's page of a name can be of another, or of several.
                .filter(|d| {
                    d.provider != "lastfm"
                        || !passed_over && !super::biography::names_several(&d.text)
                })
                .filter_map(|d| {
                    let original = head.original_language.as_deref();
                    Some((
                        suits(d.language.as_deref(), &d.text, language, original)?,
                        d,
                    ))
                })
                .min_by_key(|(rank, d)| {
                    // For a shared name a text found by ID goes before
                    // Last.fm's, found by name.
                    (
                        *rank == 5,
                        shared && d.provider == "lastfm",
                        // Discogs states no language, and its text still stays
                        // before one that came later. Wikipedia is asked only
                        // where there was none, so it displaces nothing.
                        BEHIND.contains(&d.provider.as_str()) && d.provider != "wikipedia",
                        *rank,
                        trust(&d.provider),
                    )
                })
                .map(|(_, d)| d)
        };
        let told = text(&["overview", "biography", "note"]);
        // These sources ask to be named wherever their texts show.
        let told_by = told
            .filter(|d| BEHIND.contains(&d.provider.as_str()))
            .map(|d| Evidence {
                source: d.provider.clone(),
                language: d.language.clone(),
                rule: "provider_text".into(),
            });
        let overview = told
            .map(|d| match d.provider.as_str() {
                "musicbrainz" => super::annotation::plain(&d.text),
                _ => d.text.clone(),
            })
            .filter(|text| !text.is_empty());
        let tagline = text(&["tagline"]).map(|d| d.text.clone());
        let original_title = original.map(|t| t.title.clone());
        let mut aliases: BTreeSet<String> = names.iter().map(|t| t.title.clone()).collect();
        aliases.insert(head.title.clone());
        aliases.remove(&title);
        let known = (head.kind == "artist").then(|| {
            names
                .iter()
                .filter(|t| t.r#type != "search hint")
                .map(|t| t.title.clone())
                .chain([head.title.clone(), title.clone()])
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect()
        });
        let languages: BTreeSet<String> = names
            .iter()
            .filter_map(|t| t.language.clone())
            .chain(described.iter().filter_map(|d| d.language.clone()))
            .collect();

        let mut artwork: Vec<(u8, Image)> = pictures
            .remove(&id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let rank = locale(p.language.as_deref(), language, false);
                let size = |v: Option<i32>| v.and_then(|v| u32::try_from(v).ok());
                let image = Image {
                    id: hex::encode(Sha256::digest(format!(
                        "{}|{}|{}",
                        p.provider, p.r#type, p.url
                    ))),
                    source: p.provider,
                    category: p.r#type,
                    path: p.url,
                    thumbnail: p.thumbnail_url,
                    language: p.language,
                    width: size(p.width),
                    height: size(p.height),
                    likes: size(p.likes),
                    votes: size(p.votes),
                    score: p.score,
                };
                (rank, image)
            })
            .collect();
        artwork.sort_by_key(|(rank, i)| {
            (
                i.category.clone(),
                std::cmp::Reverse(i.likes),
                *rank,
                trust(&i.source),
                std::cmp::Reverse(
                    u64::from(i.width.unwrap_or(0)) * u64::from(i.height.unwrap_or(0)),
                ),
            )
        });

        if depth == Depth::Top {
            artwork.dedup_by(|next, kept| next.1.category == kept.1.category);
        }

        let mut ids = claims(
            external
                .get(&id)
                .into_iter()
                .flatten()
                .map(|r| (r.1.as_str(), r.2.as_str())),
        );
        if head.musicbrainz {
            ids.insert("musicbrainz".into(), head.uuid.to_string());
        }

        let mut named = genres.remove(&id).unwrap_or_default();
        let moods = moods(&mut named);
        let (genre_names, keywords) = genre_lists(named, passed_over);
        let sites = websites.remove(&id).unwrap_or_default();
        // MusicBrainz names a shop's artist or album by its address alone.
        if head.musicbrainz {
            let kind = match head.kind.as_str() {
                "album" => "release_group",
                "song" => "recording",
                kind => kind,
            };
            let addresses: Vec<Link> = sites
                .iter()
                .filter(|s| s.3 == "musicbrainz")
                .map(|s| Link {
                    relation: "url".into(),
                    title: s.2.clone(),
                    role: Some(s.1.clone()),
                    ..Default::default()
                })
                .collect();
            for (scheme, value) in super::music::crosswalks(kind, &addresses) {
                ids.entry(scheme).or_insert(value);
            }
        }
        let homepage = sites
            .iter()
            .filter(|s| s.1 == "home page")
            .min_by_key(|s| trust(&s.3))
            .map(|s| s.2.clone());
        let events: Vec<ReleaseEvent> = releases
            .remove(&id)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, region, date, certification, format)| ReleaseEvent {
                region,
                date,
                certification,
                format: format.and_then(|f| f.parse().ok()),
            })
            .collect();

        let mut mine = edges.remove(&id).unwrap_or_default();
        // The seasons that TheXEM makes of a show.
        let mapped = head.kind == "season" && head.number.is_some_and(|n| n < 0);
        let rows: Vec<order::Row> = if head.kind == "show" {
            mine.iter()
                .filter(|e| e.relation == "placement")
                .filter_map(|e| {
                    let place = shown.get(&e.other_id).copied();
                    Some((e.other_id, (e.medium?, e.position?), place))
                })
                .collect()
        } else {
            Vec::new()
        };
        let made = order::seasons(&rows);
        let ordered = !made.new.is_empty();
        let split = order::parts(&rows);
        if mapped {
            for edge in &mut mine {
                if edge.relation == "mapped_episode" {
                    edge.relation = "episode".into();
                }
            }
            mine.sort_by_key(|e| (e.relation.clone(), e.position));
        }
        // TVDB's positions for files that only give an absolute number.
        let mut absolutes = HashMap::<i32, Placement>::new();
        if !ordered && head.kind == "show" && head.anime {
            let aired: Vec<absolute::Aired<'_>> = mine
                .iter()
                .filter(|e| e.relation == "placement")
                .filter_map(|e| {
                    let rows = numbers.get(&e.other_id)?;
                    let tvdb =
                        |ordering: &str| rows.iter().find(|r| r.4 == "tvdb" && r.1 == ordering);
                    let place = tvdb("tvdb")?;
                    Some(absolute::Aired {
                        episode_id: e.other_id,
                        season: place.2,
                        episode: place.3.parse().ok()?,
                        absolute: tvdb("tvdb absolute").and_then(|r| r.3.parse().ok()),
                        date: targets.get(&e.other_id)?.date.as_deref(),
                    })
                })
                .collect();
            let dated: BTreeMap<i32, Option<&str>> = mine
                .iter()
                .filter(|e| e.relation == "season")
                .filter_map(|e| {
                    let number = e.position.filter(|n| *n > 0)?;
                    Some((number, targets.get(&e.other_id)?.date.as_deref()))
                })
                .collect();
            if let Some(count) = head.episode_count
                && let Some(rows) = absolute::verified(&aired, &dated, count)
            {
                for (episode, season, number, position) in rows {
                    absolutes.insert(
                        episode,
                        Placement {
                            scheme: absolute::SCHEME.into(),
                            season,
                            episode: number.to_string(),
                            absolute: Some(position.to_string()),
                        },
                    );
                }
            }
        }
        let named = |other: i32| targets.get(&other).map(|t| t.title.clone());
        let series_id = head
            .show_id
            .and_then(|s| targets.get(&s))
            .and_then(|s| {
                let known = s.ids();
                known.get("tmdb").or_else(|| known.get("tvdb")).cloned()
            })
            .unwrap_or_default();
        let count = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
        let season_order: Vec<SeasonRange> = split
            .iter()
            .flatten()
            .map(|part| {
                let season = mine
                    .iter()
                    .find(|e| e.relation == "season" && e.position == Some(-part.season))
                    .and_then(|e| targets.get(&e.other_id));
                let first = mine
                    .iter()
                    .find(|e| e.relation == "placement" && e.position == Some(part.first))
                    .and_then(|e| targets.get(&e.other_id));
                SeasonRange {
                    entity_id: season.map(|t| t.uuid),
                    season: part.season,
                    first_episode: part.first,
                    last_episode: part.last,
                    anidb_id: season.and_then(|t| t.ids().get("anidb").cloned()),
                    date: first.and_then(|t| t.date.clone()),
                    poster: season.and_then(|t| t.url.clone()),
                }
            })
            .collect();
        let order_of = ids
            .get("tmdb")
            .cloned()
            .unwrap_or_else(|| series_id.clone());
        let mut evidence = BTreeMap::new();
        evidence.extend(told_by.map(|by| ("overview".to_owned(), by)));
        if ordered || mapped {
            evidence.insert(
                "season_order".to_owned(),
                Evidence {
                    source: "thexem".into(),
                    language: None,
                    rule: "tvdb_absolute".into(),
                },
            );
        }
        if mapped {
            ids.insert(
                "thexem_order".into(),
                format!("{series_id}/{}", head.number.unwrap_or_default().abs()),
            );
        }
        let detail = match head.kind.as_str() {
            "movie" => Detail::Movie(Film {
                budget: count(head.budget),
                revenue: count(head.revenue),
                runtime: head.runtime,
                status: head.status,
                tagline,
                original_language: head.original_language,
                countries: head.countries,
                languages: head.languages,
                keywords,
                homepage,
                releases: events,
                popularity: head.popularity.map(f64::from),
                adult: head.adult,
                animation: head.animation,
            }),
            "person" => Detail::Person(Person {
                birth_place: head.birth_place,
                died: head.died,
                department: head.department,
                homepage,
                gender: match head.gender.as_deref() {
                    Some("Female") => Some(1),
                    Some("Male") => Some(2),
                    Some("Non-binary") => Some(3),
                    _ => None,
                },
                popularity: head.popularity.map(f64::from),
            }),
            "show" => {
                let network = mine
                    .iter()
                    .find(|e| e.relation == "network")
                    .and_then(|e| named(e.other_id));
                let previous = head.previous_episode;
                let next = head.next_episode;
                let next_air_date = next.as_ref().and_then(|e| e.date.clone());
                let broadcast = (head.air_days.is_some()
                    || head.air_time.is_some()
                    || head.timezone.is_some()
                    || head.web_channel.is_some()
                    || previous.is_some()
                    || next.is_some())
                .then(|| Broadcast {
                    network,
                    web_channel: head.web_channel,
                    country: head.channel_country,
                    days: head.air_days.unwrap_or_default(),
                    time: head.air_time,
                    timezone: head.timezone,
                    previous,
                    next,
                    official_site: homepage.clone(),
                    source_url: ids
                        .get("tvmaze")
                        .map(|id| format!("https://www.tvmaze.com/shows/{id}"))
                        .unwrap_or_default(),
                });
                let series = Series {
                    original_language: head.original_language,
                    status: head.status,
                    format: head.format,
                    in_production: head.in_production,
                    last_air_date: head.last_date,
                    seasons: match &split {
                        Some(parts) => Some(parts.len() as i32),
                        None => head.season_count,
                    },
                    season_order,
                    episodes: head.episode_count,
                    runtimes: head.runtime.into_iter().collect(),
                    languages: head.languages,
                    countries: head.countries,
                    keywords,
                    certifications: events
                        .into_iter()
                        .filter_map(|e| Some((e.region, e.certification?)))
                        .collect(),
                    homepage,
                    next_air_date,
                    broadcast,
                };
                if head.anime {
                    Detail::Anime(series)
                } else {
                    Detail::Tv(series)
                }
            }
            "season" => {
                let season = Season {
                    series_id,
                    number: head.number.unwrap_or_default().abs(),
                    episode_count: head.episode_count,
                    anidb_entry: ids.get("anidb").cloned(),
                };
                if head.anime {
                    Detail::AnimeSeason(season)
                } else {
                    Detail::Season(season)
                }
            }
            "episode" => {
                let episode = Episode {
                    series_id,
                    season: head.season_number.unwrap_or_default(),
                    episode: head.number.unwrap_or_default(),
                    category: head.episode_type,
                    production_code: head.production_code,
                    runtime: head.runtime,
                };
                if head.anime {
                    Detail::AnimeEpisode(episode)
                } else {
                    Detail::Episode(episode)
                }
            }
            "collection" => Detail::Collection,
            "artist" => Detail::Artist(Artist {
                category: head.artist_type,
                gender: head.gender,
                sort_name: head.sort_title,
                area: head.area,
                country: head.country,
                ended: head.ended,
                end_date: head.end_date,
                disambiguation: head.disambiguation,
            }),
            "album" => Detail::ReleaseGroup(Album {
                primary_type: head.album_type,
                secondary_types: head.other_types,
                disambiguation: head.disambiguation,
            }),
            "release" => {
                let mut media = BTreeMap::<i32, i32>::new();
                for edge in mine.iter().filter(|e| e.relation == "track") {
                    *media.entry(edge.medium.unwrap_or(1)).or_default() += 1;
                }
                Detail::Release(Release {
                    primary_type: head.release_kind,
                    barcode: head.barcode,
                    country: head.country,
                    script: head.script,
                    language: head.original_language,
                    status: head.release_status,
                    media: media
                        .into_iter()
                        .map(|(position, tracks)| Medium {
                            position,
                            track_count: Some(tracks),
                            ..Default::default()
                        })
                        .collect(),
                })
            }
            "song" => Detail::Recording(Recording {
                duration_ms: head.length_ms.map(i64::from),
                video: head.is_video,
                isrcs: head.isrcs.unwrap_or_default(),
                disambiguation: head.disambiguation,
                explicit: marks.get(&(None, id)).copied(),
            }),
            "work" => Detail::Work(Work {
                category: head.work_type,
                iswcs: head.iswcs.unwrap_or_default(),
                languages: head.work_languages,
            }),
            "book" => {
                let people = |job: &str| -> Vec<String> {
                    mine.iter()
                        .filter(|e| e.role.as_deref() == Some(job))
                        .filter_map(|e| named(e.other_id))
                        .collect()
                };
                let format = match head.book_format.as_deref() {
                    Some("ebook") => heya_metadata_api::BookFormat::Ebook,
                    Some("audiobook") => heya_metadata_api::BookFormat::Audiobook,
                    _ => heya_metadata_api::BookFormat::Print,
                };
                let book = heya_metadata_api::BookDetails {
                    format,
                    openlibrary_work: ids.get("openlibrary_work").cloned(),
                    authors: people("author"),
                    narrators: people("narrator"),
                    language: head.original_language,
                    publisher: mine
                        .iter()
                        .find(|e| e.relation == "publisher")
                        .and_then(|e| named(e.other_id)),
                    published: head.date.clone(),
                    edition: head.book_edition,
                };
                if head.book_format.as_deref() == Some("audiobook") {
                    Detail::Audiobook(book)
                } else {
                    Detail::Book(book)
                }
            }
            // The API has no record of this kind.
            _ => continue,
        };

        let mut links = Vec::with_capacity(mine.len());
        for edge in mine {
            // The authors and narrators of a book are in its detail.
            if head.kind == "book" && matches!(edge.role.as_deref(), Some("author" | "narrator")) {
                continue;
            }
            let Some(target) = targets.get(&edge.other_id) else {
                continue;
            };
            let mut edge = edge;
            // A negative number is a mapped season, listed only while it splits.
            let part = (head.kind == "show" && edge.relation == "season")
                .then_some(edge.position)
                .flatten()
                .filter(|n| *n < 0)
                .map(|n| -n);
            if let Some(number) = part {
                if !made.new.contains(&number) {
                    continue;
                }
                edge.position = Some(number);
                edge.provider = Some("thexem".into());
            } else if (ordered || !made.kept.is_empty())
                && head.kind == "show"
                && edge.relation == "season"
                && let Some(number) = edge.position.filter(|n| *n > 0)
            {
                if made.kept.contains(&number) {
                    edge.provider = Some("thexem".into());
                } else {
                    edge.relation = "source_season".into();
                }
            }
            let network = (edge.relation == "network").then_some("network");
            let target_kind = api_kind(&target.kind, target.anime, network);
            let provider = edge.provider.as_deref();
            let mut places = if matches!(edge.relation.as_str(), "placement" | "episode") {
                placements(edge.other_id)
            } else {
                Vec::new()
            };
            places.extend(absolutes.get(&edge.other_id).cloned());
            if mapped
                && edge.relation == "episode"
                && let Some(number) = edge.score.take()
                && let Some(season) = edge.medium.take()
            {
                places.push(Placement {
                    scheme: "tmdb_order".into(),
                    season,
                    episode: (number as i32).to_string(),
                    absolute: Some((number as i32).to_string()),
                });
            }
            let mut external_ids = target.ids();
            if edge.relation == "label"
                && let Some(number) = &edge.track_number
            {
                external_ids.insert("catalog_number".into(), number.clone());
            }
            let image_source = target
                .image_provider
                .clone()
                .filter(|p| Some(p.as_str()) != provider);
            let pointed = match part {
                Some(number) => Some(Reference {
                    kind: "anime_season".into(),
                    scheme: "thexem_order".into(),
                    value: format!("{order_of}/{number}"),
                }),
                None => reference(target, target_kind, provider),
            };
            // The ID that names the target is one of its IDs, whether or not a
            // row says so yet.
            if let Some(named) = pointed.as_ref().filter(|p| p.scheme == "musicbrainz") {
                external_ids
                    .entry("musicbrainz".into())
                    .or_insert_with(|| named.value.clone());
            }
            let explicit = matches!(
                edge.relation.as_str(),
                "track" | "store_track" | "top_track"
            )
            .then(|| {
                marks
                    .get(&(Some(id), edge.other_id))
                    .or_else(|| marks.get(&(None, edge.other_id)))
                    .copied()
            })
            .flatten();
            // The lists of a MusicBrainz record come from its own rows, which
            // name no provider.
            let listed = matches!(
                edge.relation.as_str(),
                "release_group" | "release" | "track" | "label" | "artist_credit"
            )
            .then(|| pointed.as_ref().filter(|p| p.scheme == "musicbrainz"))
            .flatten()
            .map(|p| p.scheme.clone());
            links.push(Link {
                explicit,
                title: match part {
                    Some(number) => format!("Season {number}"),
                    None => edge.title.unwrap_or_else(|| target.title.clone()),
                },
                target: pointed,
                entity_id: Some(target.uuid),
                role: edge.role,
                character: edge.character,
                medium: edge.medium,
                track_number: edge.track_number.filter(|_| edge.relation == "track"),
                duration_ms: edge.duration_ms.map(i64::from),
                external_ids,
                placements: places,
                position: edge.position,
                score: edge.score.map(f64::from),
                release_type: target.release_type.clone(),
                date: target.date.clone(),
                image: target.url.clone(),
                image_thumbnail: target.thumbnail_url.clone(),
                image_source,
                image_likes: target.likes.and_then(|v| u32::try_from(v).ok()),
                source: edge.provider.or(listed),
                relation: edge.relation,
                ..Default::default()
            });
        }
        fold_recommendations(&mut links);
        for (_, site, key, role, name, provider) in videos.remove(&id).unwrap_or_default() {
            links.push(Link {
                source: Some(provider),
                relation: "video".into(),
                title: name.unwrap_or_else(|| key.clone()),
                role: Some(role),
                target: Some(Reference {
                    kind: "video".into(),
                    scheme: site,
                    value: key,
                }),
                ..Default::default()
            });
        }
        for (_, role, url, provider) in sites {
            if role != "home page" {
                links.push(Link {
                    source: Some(provider),
                    relation: "url".into(),
                    title: url,
                    role: Some(role),
                    ..Default::default()
                });
            }
        }

        let mut watch = None;
        for offer in offers.remove(&id).unwrap_or_default() {
            let watch = watch.get_or_insert_with(|| WatchAvailability {
                attribution: "JustWatch".into(),
                providers: BTreeMap::new(),
                regions: BTreeMap::new(),
            });
            watch
                .providers
                .entry(offer.service.clone())
                .or_insert(WatchProvider {
                    name: offer.name,
                    logo_path: offer.logo,
                    title_url: None,
                });
            let category = match offer.r#type.as_str() {
                "subscription" => "stream",
                other => other,
            };
            watch
                .regions
                .entry(offer.region)
                .or_insert_with(|| WatchRegion {
                    url: offer.url.unwrap_or_default(),
                    offers: BTreeMap::new(),
                })
                .offers
                .entry(category.into())
                .or_default()
                .push(offer.service);
        }
        if let Some(watch) = &mut watch {
            super::watch::apply_title_links(watch, &detail);
        }
        let mut counts = BTreeMap::new();
        for link in &links {
            *counts.entry(link.relation.clone()).or_default() += 1;
        }
        let record = Record {
            id: head.uuid,
            language: language.into(),
            title,
            original_title,
            overview,
            aliases: aliases.into_iter().collect(),
            names: known,
            date: head.date.or(shop_date),
            genres: genre_names,
            moods,
            // Only availability and the provider ID cross the wire.
            lyrics: lyrics.remove(&id),
            metrics: BTreeMap::new(),
            ratings: scores
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .filter(|score| !(passed_over && score.provider == "lastfm"))
                .map(|s| Rating {
                    source: s.provider,
                    system: s.site,
                    value: f64::from(s.value),
                    scale: f64::from(s.scale),
                    votes: s.votes.and_then(|v| u64::try_from(v).ok()),
                })
                .collect(),
            artwork: artwork.into_iter().map(|a| a.1).collect(),
            watch,
            detail,
            counts,
            evidence,
            policy: 1,
            listed: head.listed,
            filling: head.filling,
            ids,
        };
        built.insert(
            id,
            Stored {
                item_id: id,
                revision: head.revision,
                languages: languages.into_iter().collect(),
                record,
                links,
            },
        );
    }
    Ok(items.iter().filter_map(|id| built.remove(id)).collect())
}

#[cfg(test)]
mod tests {
    use super::{genre_lists, suits};

    #[test]
    fn a_joined_genre_gives_way_to_its_parts() {
        let row = |name: &str, parts: &[&str]| {
            let parts = parts.iter().map(|part| part.to_string()).collect();
            let joined = name.contains(" & ").then_some(parts);
            (1, "genre".into(), name.into(), "tmdb".into(), joined)
        };
        let joined = || row("Sci-Fi & Fantasy", &["Science Fiction", "Fantasy"]);
        let list = |rows| genre_lists(rows, false).0;
        assert_eq!(
            list(vec![row("Drama", &[]), joined()]),
            ["Drama", "Science Fiction", "Fantasy"]
        );
        assert_eq!(
            list(vec![joined(), row("science fiction", &[])]),
            ["science fiction"]
        );
    }

    #[test]
    fn a_text_is_shown_only_in_a_language_that_suits() {
        let rank = |tag, text, original| suits(tag, text, "en-US", original);
        assert_eq!(rank(Some("en-GB"), "A story", None), Some(1));
        assert_eq!(rank(Some("da-DK"), "En historie", Some("da")), Some(5));
        assert_eq!(rank(Some("ar-SA"), "قصة", Some("en")), None);
        assert_eq!(rank(Some("da-DK"), "En historie", None), None);
        // Without a stated language the script decides.
        assert_eq!(rank(None, "A story of 東京", None), Some(4));
        assert_eq!(rank(None, "東京の物語", None), None);
        assert_eq!(rank(None, "東京の物語", Some("ja")), Some(4));
        assert_eq!(suits(None, "東京の物語", "ja-JP", None), Some(4));
        // English goes before the original language.
        assert_eq!(
            suits(Some("en-US"), "A story", "da-DK", Some("ja")),
            Some(3)
        );
    }
}
