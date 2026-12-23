//! Name searches over the music tables. A name matches exactly by its folded
//! form or an alias. Albums, artists and works also match by whole words in
//! their order, and artists by part of a word, through the trigram indexes.
//! Each search is one statement.
use super::{TYPES, kinds, pg::Mirror};
use crate::catalog::{lookup::name_key, model::Link, music, store_search};
use anyhow::{Result, ensure};
use lru::LruCache;
use sqlx::AssertSqlSafe;
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

mod rank;

/// Kinds that also match by words.
const WORDS: [&str; 3] = ["artist", "release-group", "work"];
/// Partial matches read from each index. A common word matches far more, and
/// ranking all of them would read them all.
const CAP: i64 = 1000;

pub(crate) struct SearchHit {
    /// MusicBrainz identifier, never a Heya catalog UUID.
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub description: String,
    pub date: String,
    pub total: i64,
    pub heya_id: Option<Uuid>,
}

/// What a search asks for.
#[derive(Default)]
pub(crate) struct Find<'a> {
    pub q: &'a str,
    pub kinds: &'a [&'a str],
    /// Only records titled or also known as `q`, no parts of names.
    pub exact: bool,
    /// Only records with this year, when set.
    pub year: Option<i32>,
    /// Records of this year come first among equal ones.
    pub prefer_year: Option<i32>,
    /// Only records whose credit contains this folded name.
    pub credited: &'a str,
    pub limit: i64,
    pub offset: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct Match {
    pub total: i64,
    /// The MusicBrainz name of the kind.
    pub kind: String,
    pub mbid: Uuid,
    pub title: String,
    pub date: String,
    /// 0 title, 1 alias, 2 start of a name, 3 part of a name.
    pub rank: i32,
    pub description: String,
    /// Of an artist, the date of its latest release.
    pub latest: String,
}

impl Match {
    pub fn kind(&self) -> &'static str {
        TYPES
            .iter()
            .copied()
            .find(|k| *k == self.kind)
            .unwrap_or_default()
    }
}

fn like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The longest word of a search, which the trigram index needs.
fn anchor(q: &str) -> &str {
    q.split(|c: char| !c.is_alphanumeric())
        .max_by_key(|s| s.chars().count())
        .unwrap_or_default()
}

/// The date that a search shows for item `i`: of the things that are released.
const DATE: &str = "coalesce(CASE WHEN i.kind IN ('album','release','song') THEN i.date END,'')";

/// What tells item `item` apart when it has no disambiguation: its type, the
/// primary type of an album, or the country.
fn description(item: &str) -> String {
    let kinds: Vec<String> = [
        ("artist", "artists", true),
        ("label", "labels", true),
        ("album", "albums", false),
        ("area", "areas", false),
        ("place", "places", false),
        ("event", "events", false),
        ("instrument", "instruments", false),
        ("work", "works", false),
    ]
    .iter()
    .map(|&(kind, table, country)| {
        let value = if country {
            "coalesce(t.name,(SELECT c.name FROM terms c WHERE c.id=d.country_id))"
        } else {
            "t.name"
        };
        format!(
            "WHEN '{kind}' THEN (SELECT {value} FROM {table} d
             LEFT JOIN terms t ON t.id=d.type_id WHERE d.item_id={item}.id)"
        )
    })
    .collect();
    format!(
        "coalesce({item}.disambiguation,CASE {item}.kind {}
         WHEN 'release' THEN (SELECT c.name FROM releases d JOIN terms c ON c.id=d.country_id
             WHERE d.item_id={item}.id) END,'')",
        kinds.join(" ")
    )
}

/// The words of `$2` as `words()` splits a name.
const PHRASE: &str = "phraseto_tsquery('pg_catalog.simple'::regconfig,regexp_replace(lower(
    normalize(regexp_replace(normalize($2,NFKD),'[\\u0300-\\u036f]+','','g'),NFKC)
    COLLATE \"pg_c_utf8\"),'[^[:alnum:]]+',' ','g'))";

impl Mirror {
    pub(crate) async fn find(&self, find: &Find<'_>) -> Result<Vec<Match>> {
        let q = find.q.trim().to_lowercase();
        let wanted: Vec<&str> = find.kinds.iter().copied().filter(|k| self.has(k)).collect();
        if q.is_empty() || wanted.is_empty() {
            return Ok(Vec::new());
        }
        // Names without the guests that a title can carry. One of punctuation
        // alone has no folded form.
        let mut keys: Vec<String> = [q.clone(), store_search::split_featured(&q).0]
            .into_iter()
            .filter(|name| !name_key(name).is_empty())
            .collect();
        keys.dedup();
        // Names of our own, so they can be written into the statement and the
        // planner can match them to the partial indexes.
        let list = |kinds: &[&str]| {
            kinds
                .iter()
                .map(|k| format!("'{}'", kinds::item_kind(k)))
                .collect::<Vec<_>>()
                .join(",")
        };
        let all = list(&wanted);

        let mut hits = Vec::new();
        if let Ok(id) = Uuid::parse_str(&q) {
            hits.push(format!(
                "SELECT i.id,0 AS rank FROM items i WHERE i.uuid='{id}' AND i.kind IN ({all})"
            ));
        } else if keys.is_empty() {
            // Few names are like that.
            hits.push(format!(
                "SELECT i.id,0 AS rank FROM items i
                 WHERE i.kind IN ({all}) AND fold(i.title)='' AND lower(i.title) LIKE $3"
            ));
        } else {
            const KEYS: &str = "ANY(ARRAY(SELECT fold(k) FROM unnest($1::text[]) k))";
            hits.push(format!(
                "SELECT i.id,0 AS rank FROM items i WHERE i.kind IN ({all}) AND fold(i.title)={KEYS}"
            ));
            hits.push(format!(
                "SELECT a.item_id,1 FROM titles a JOIN items i ON i.id=a.item_id
                 WHERE fold(a.title)={KEYS} AND a.provider='musicbrainz' AND i.kind IN ({all})"
            ));
            if wanted.contains(&"artist") {
                hits.push(format!(
                    "SELECT i.id,1 FROM items i WHERE i.kind='artist' AND i.sort_title IS NOT NULL
                     AND fold(i.sort_title)={KEYS}"
                ));
            }
            // Short words match nearly everything.
            let partial = !find.exact && anchor(&q).chars().nth(2).is_some();
            let worded: Vec<&str> = WORDS
                .into_iter()
                .filter(|k| partial && wanted.contains(k))
                .collect();
            if !worded.is_empty() {
                let of = list(&worded);
                let rank = "CASE WHEN lower(x.name) LIKE $4 THEN 2 ELSE 3 END";
                // One kind after the other, so that each can use its own index.
                // Without the materialized matches the planner walks every
                // item of the kind, to stop at the limit.
                let kinds = worded
                    .iter()
                    .map(|k| {
                        format!(
                            "(WITH m AS MATERIALIZED (SELECT i.id,i.title AS name FROM items i
                               WHERE words(i.title) @@ {PHRASE} AND i.kind='{}')
                              SELECT id,name FROM m LIMIT {CAP})",
                            kinds::item_kind(k)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ");
                hits.push(format!(
                    "SELECT x.id,{rank} FROM (SELECT * FROM ({kinds}) y LIMIT {CAP}) x"
                ));
                hits.push(format!(
                    "SELECT x.id,{rank} FROM (SELECT a.item_id AS id,a.title AS name FROM titles a
                     JOIN items i ON i.id=a.item_id WHERE words(a.title) @@ {PHRASE}
                       AND a.provider='musicbrainz' AND i.kind IN ({of}) LIMIT {CAP}) x"
                ));
            }
            if partial && wanted.contains(&"artist") {
                let rank = "CASE WHEN lower(x.name) LIKE $4 THEN 2 ELSE 3 END";
                hits.push(format!(
                    "SELECT x.id,{rank} FROM (SELECT i.id,i.title AS name FROM items i
                     WHERE i.kind='artist' AND lower(i.title) LIKE $3 LIMIT {CAP}) x"
                ));
                hits.push(format!(
                    "SELECT x.id,{rank} FROM (SELECT a.item_id AS id,a.title AS name FROM titles a
                     JOIN items i ON i.id=a.item_id WHERE lower(a.title) LIKE $3
                       AND a.provider='musicbrainz' AND i.kind='artist' LIMIT {CAP}) x"
                ));
            }
        }
        let description = description("p");
        let kind = kinds::sql_name("p.kind");
        let sql = format!(
            "WITH hit AS (SELECT id,min(rank)::int4 AS rank FROM ({}) h GROUP BY id),
             found AS (
                 SELECT i.id,i.kind,i.uuid,i.title,i.disambiguation,hit.rank,{DATE} AS date
                 FROM hit JOIN items i ON i.id=hit.id
                 WHERE EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
                   AND ($5='' OR strpos(fold((SELECT string_agg(c.name||coalesce(c.join_phrase,''),''
                        ORDER BY c.position) FROM artist_credit_names c WHERE c.artist_credit_id=
                        CASE i.kind
                          WHEN 'song' THEN (SELECT artist_credit_id FROM songs WHERE item_id=i.id)
                          WHEN 'album' THEN (SELECT artist_credit_id FROM albums WHERE item_id=i.id)
                          WHEN 'release' THEN (SELECT artist_credit_id FROM releases WHERE item_id=i.id)
                        END)),fold($5))>0)
             ),
             page AS (
                 SELECT *,count(*) OVER () AS total,row_number() OVER (ORDER BY rank,
                        $7<>'' AND left(date,4)<>$7,kind<>'artist',lower(title),kind::text,uuid) AS place
                 FROM found WHERE $6='' OR left(date,4)=$6
                 ORDER BY place LIMIT $8 OFFSET $9
             )
             SELECT p.total,{kind} AS kind,p.uuid AS mbid,p.title,p.date,p.rank,
                 {description} AS description,
                 coalesce((SELECT a.latest_release FROM artists a WHERE a.item_id=p.id),'') AS latest
             FROM page p ORDER BY p.place",
            hits.join(" UNION ALL ")
        );
        let year = |year: Option<i32>| year.map(|y| y.to_string()).unwrap_or_default();
        let escaped = like(&q);
        // Which of $1 to $4 a statement uses depends on the query. All are
        // bound with their types, so an unused one is allowed.
        Ok(sqlx::query_as(AssertSqlSafe(sql))
            .bind(&keys)
            .bind(&q)
            .bind(format!("%{escaped}%"))
            .bind(format!("{escaped}%"))
            .bind(find.credited)
            .bind(year(find.year))
            .bind(year(find.prefer_year))
            .bind(find.limit)
            .bind(find.offset)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The search of the MusicBrainz pages.
    pub(crate) async fn search(
        &self,
        q: &str,
        kind: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<SearchHit>> {
        ensure!(
            !q.trim().is_empty()
                && q.len() <= 256
                && (kind.is_empty() || TYPES.contains(&kind))
                && (1..=100).contains(&limit)
                && (0..=100_000).contains(&offset),
            "invalid mirror search"
        );
        let one = [kind];
        let found = self
            .find(&Find {
                q,
                kinds: if kind.is_empty() { TYPES } else { &one },
                limit,
                offset,
                ..Default::default()
            })
            .await?;
        Ok(found
            .into_iter()
            .map(|m| SearchHit {
                id: m.mbid,
                kind: m.kind,
                total: m.total,
                title: m.title,
                description: m.description,
                date: m.date,
                heya_id: Some(m.mbid),
            })
            .collect())
    }

    /// The unfiltered directory pages one kind in ID order, with a cursor in
    /// either direction. It does not count the whole kind for every page.
    pub(crate) async fn directory(
        &self,
        kind: &str,
        after: Option<Uuid>,
        limit: i64,
        reverse: bool,
    ) -> Result<Vec<SearchHit>> {
        ensure!(
            TYPES.contains(&kind) && (1..=101).contains(&limit),
            "invalid directory page"
        );
        let (op, order) = if reverse { ("<", "DESC") } else { (">", "ASC") };
        let cursor = after.map_or(String::new(), |id| format!("AND i.uuid {op} '{id}'"));
        let description = description("i");
        let sql = format!(
            "SELECT i.uuid,i.title,{DATE},{description} FROM items i
             WHERE i.kind='{}' {cursor}
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
             ORDER BY i.uuid {order} LIMIT $1",
            kinds::item_kind(kind)
        );
        let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, title, date, description)| SearchHit {
                id,
                kind: kind.into(),
                title,
                description,
                date,
                total: 0,
                heya_id: Some(id),
            })
            .collect())
    }
}

/// Image references for visible artist cards only. Never copy a release
/// cover into the artist's record or resolve a storefront by name.
#[derive(Clone, Copy, Default)]
pub(crate) struct ArtistPreview {
    pub deezer: Option<u64>,
    pub group: Option<Uuid>,
}

// Keep both hits and misses until an update or date change.
type Recent = LruCache<(u64, u64, Uuid), ArtistPreview>;
static RECENT: LazyLock<Mutex<Recent>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())));

impl Mirror {
    pub(crate) async fn artist_previews(
        &self,
        artists: &[Uuid],
    ) -> Result<HashMap<Uuid, ArtistPreview>> {
        let day = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86400;
        let key = |id| (self.version, day, id);
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        {
            let mut recent = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
            // Half a million albums credit them, and none is theirs.
            for &id in artists.iter().filter(|id| **id != music::VARIOUS_ARTISTS) {
                if let Some(&hint) = recent.get(&key(id)) {
                    found.insert(id, hint);
                } else {
                    missing.push(id);
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        type Row = (Uuid, Option<Uuid>, Vec<String>, Vec<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.uuid,
                 (SELECT g.uuid FROM artist_credit_names c
                  JOIN albums al ON al.artist_credit_id=c.artist_credit_id
                  JOIN items g ON g.id=al.item_id
                  WHERE c.artist_id=a.id AND g.date<=to_char(now(),'YYYY-MM-DD')
                  ORDER BY g.date DESC,g.id DESC LIMIT 1),
                 ARRAY(SELECT w.type FROM websites w WHERE w.item_id=a.id
                       AND w.url LIKE '%deezer.com/%' ORDER BY w.type,w.url),
                 ARRAY(SELECT w.url FROM websites w WHERE w.item_id=a.id
                       AND w.url LIKE '%deezer.com/%' ORDER BY w.type,w.url)
             FROM items a
             WHERE a.uuid=ANY($1) AND a.kind='artist'
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=a.id)",
        )
        .bind(&missing)
        .fetch_all(&self.pool)
        .await?;
        for (id, group, roles, addresses) in rows {
            let links: Vec<_> = roles
                .into_iter()
                .zip(addresses)
                .map(|(role, title)| Link {
                    relation: "url".into(),
                    role: Some(role),
                    title,
                    ..Default::default()
                })
                .collect();
            let hint = ArtistPreview {
                deezer: music::crosswalks("artist", &links)
                    .get("deezer")
                    .and_then(|id| id.parse().ok()),
                group,
            };
            RECENT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(key(id), hint);
            found.insert(id, hint);
        }
        Ok(found)
    }
}
