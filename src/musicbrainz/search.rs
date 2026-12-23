//! Name searches over the `mb` tables. A name matches exactly by its folded
//! form or an alias. Artists, release groups and works also match by part of
//! a name, through the trigram indexes. Each search is one statement.
use super::{
    TYPES,
    pg::{KINDS, Mirror, kind_id},
};
use crate::{
    archive::{self, ClickHouse},
    catalog::{lookup::name_key, model::Link, music, search, store_search},
};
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
pub(crate) use rank::maintain as maintain_ranking;
pub(super) use rank::refresh as refresh_ranking;

/// Kinds with a trigram index.
const PARTIAL: [i16; 3] = [2, 9, 11];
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
    pub kind: i16,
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
        usize::try_from(self.kind)
            .ok()
            .and_then(|k| KINDS.get(k))
            .copied()
            .unwrap_or_default()
    }
}

fn like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The date of record `i`.
const DATE: &str = "coalesce(CASE i.kind
    WHEN 9 THEN (SELECT d.date FROM mb.release_group d WHERE d.id=i.id)
    WHEN 8 THEN (SELECT d.date FROM mb.release d WHERE d.id=i.id)
    WHEN 7 THEN (SELECT d.date FROM mb.recording d WHERE d.id=i.id) END,'')";

impl Mirror {
    pub(crate) async fn find(&self, find: &Find<'_>) -> Result<Vec<Match>> {
        let q = find.q.trim().to_lowercase();
        let kinds: Vec<i16> = find
            .kinds
            .iter()
            .filter(|k| self.has(k))
            .map(|k| kind_id(k))
            .collect::<Result<_>>()?;
        if q.is_empty() || kinds.is_empty() {
            return Ok(Vec::new());
        }
        let mut keys: Vec<String> = [q.as_str(), &store_search::split_featured(&q).0]
            .into_iter()
            .map(name_key)
            .filter(|key| !key.is_empty())
            .collect();
        keys.dedup();
        // Numbers of our own, so they can be written into the statement and
        // the planner can match them to the partial indexes.
        let list: Vec<String> = kinds.iter().map(i16::to_string).collect();
        let list = list.join(",");

        let mut hits = Vec::new();
        if let Ok(id) = Uuid::parse_str(&q) {
            hits.push(format!(
                "SELECT i.id,0 AS rank FROM mb.item i
                 WHERE i.mbid='{id}' AND i.kind IN ({list}) AND i.sequence IS NOT NULL"
            ));
        } else {
            hits.push(format!(
                "SELECT i.id,0 AS rank FROM mb.item i
                 WHERE i.kind IN ({list}) AND i.name_key=ANY($1) AND i.sequence IS NOT NULL"
            ));
            hits.push(format!(
                "SELECT a.item,1 FROM mb.alias a WHERE a.kind IN ({list}) AND mb.fold(a.name)=ANY($1)"
            ));
            if kinds.contains(&2) {
                hits.push(
                    "SELECT i.id,1 FROM mb.item i WHERE i.kind=2 AND i.sort_name IS NOT NULL
                     AND mb.fold(i.sort_name)=ANY($1) AND i.sequence IS NOT NULL"
                        .into(),
                );
            }
            // A name of punctuation alone has no folded form, and few names
            // are like that.
            if keys.is_empty() {
                hits.push(format!(
                    "SELECT i.id,0 FROM mb.item i WHERE i.kind IN ({list}) AND i.name_key IS NULL
                     AND i.sequence IS NOT NULL AND lower(i.title) LIKE $2"
                ));
            }
            // Trigrams come from words of three characters and more. Without
            // one, the whole index would be read.
            let words = !find.exact && search::anchor(&q).chars().nth(2).is_some();
            for kind in PARTIAL.into_iter().filter(|k| words && kinds.contains(k)) {
                hits.push(format!(
                    "(SELECT i.id,CASE WHEN lower(i.title) LIKE $4 THEN 2 ELSE 3 END FROM mb.item i
                      WHERE i.kind={kind} AND i.sequence IS NOT NULL AND lower(i.title) LIKE $3 LIMIT {CAP})"
                ));
                hits.push(format!(
                    "(SELECT a.item,CASE WHEN lower(a.name) LIKE $4 THEN 2 ELSE 3 END FROM mb.alias a
                      WHERE a.kind={kind} AND lower(a.name) LIKE $3 LIMIT {CAP})"
                ));
            }
        }
        let sql = format!(
            "WITH hit AS (SELECT id,min(rank)::int4 AS rank FROM ({}) h GROUP BY id),
             found AS (
                 SELECT i.id,i.kind,i.mbid,i.title,i.disambiguation,i.type,i.country,hit.rank,
                        {DATE} AS date
                 FROM hit JOIN mb.item i ON i.id=hit.id
                 WHERE i.sequence IS NOT NULL
                   AND ($5='' OR strpos(mb.fold((SELECT string_agg(c.name||coalesce(c.join_phrase,''),''
                        ORDER BY c.position) FROM mb.credit_artist c WHERE c.credit=i.credit)),$5)>0)
             ),
             page AS (
                 SELECT *,count(*) OVER () AS total,row_number() OVER (ORDER BY rank,
                        $7<>'' AND left(date,4)<>$7,kind<>2,lower(title),kind,mbid) AS place
                 FROM found WHERE $6='' OR left(date,4)=$6
                 ORDER BY place LIMIT $8 OFFSET $9
             )
             SELECT p.total,p.kind,p.mbid,p.title,p.date,p.rank,
                 coalesce(p.disambiguation,
                     (SELECT t.name FROM mb.term t WHERE t.id=p.type),
                     (SELECT t.name FROM mb.release_group d JOIN mb.term t ON t.id=d.primary_type WHERE d.id=p.id),
                     (SELECT t.name FROM mb.term t WHERE t.id=p.country),'') AS description,
                 coalesce((SELECT r.latest FROM mb.artist_rank r WHERE r.artist=p.id),'') AS latest
             FROM page p ORDER BY p.place",
            hits.join(" UNION ALL ")
        );
        let year = |year: Option<i32>| year.map(|y| y.to_string()).unwrap_or_default();
        let escaped = like(&q);
        // Which of $1 to $4 a statement uses depends on the query. All are
        // bound with their types, so an unused one is allowed.
        Ok(sqlx::query_as(AssertSqlSafe(sql))
            .bind(&keys)
            .bind(&escaped)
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
        self.linked(
            found
                .into_iter()
                .map(|m| SearchHit {
                    id: m.mbid,
                    kind: m.kind().into(),
                    total: m.total,
                    title: m.title,
                    description: m.description,
                    date: m.date,
                    heya_id: None,
                })
                .collect(),
        )
        .await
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
        let cursor = after.map_or(String::new(), |id| format!("AND i.mbid {op} '{id}'"));
        let sql = format!(
            "SELECT i.mbid,i.title,{DATE},coalesce(i.disambiguation,
                 (SELECT t.name FROM mb.term t WHERE t.id=i.type),
                 (SELECT t.name FROM mb.release_group d JOIN mb.term t ON t.id=d.primary_type WHERE d.id=i.id),
                 (SELECT t.name FROM mb.term t WHERE t.id=i.country),'')
             FROM mb.item i WHERE i.kind={} AND i.sequence IS NOT NULL {cursor}
             ORDER BY i.mbid {order} LIMIT $1",
            kind_id(kind)?
        );
        let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        self.linked(
            rows.into_iter()
                .map(|(id, title, date, description)| SearchHit {
                    id,
                    kind: kind.into(),
                    title,
                    description,
                    date,
                    total: 0,
                    heya_id: None,
                })
                .collect(),
        )
        .await
    }

    /// Add the Heya IDs that the ClickHouse catalogue has for these.
    async fn linked(&self, mut hits: Vec<SearchHit>) -> Result<Vec<SearchHit>> {
        if archive::catalog_enabled() && !hits.is_empty() {
            let db = ClickHouse::connect()?;
            let linked = search::identities(&db, hits.iter().map(|h| h.id)).await?;
            for hit in &mut hits {
                hit.heya_id = linked.get(&(hit.kind.replace('-', "_"), hit.id)).copied();
            }
        }
        Ok(hits)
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
            for &id in artists {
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
            "SELECT a.mbid,g.mbid,
                 coalesce(array_agg(y.name ORDER BY l.ord_a) FILTER (WHERE u.id IS NOT NULL),'{}'),
                 coalesce(array_agg(u.address ORDER BY l.ord_a) FILTER (WHERE u.id IS NOT NULL),'{}')
             FROM mb.item a
             LEFT JOIN mb.artist_rank r ON r.artist=a.id
             LEFT JOIN mb.item g ON g.id=r.cover_group
             LEFT JOIN mb.link l ON l.a=a.id AND l.ord_a IS NOT NULL
             LEFT JOIN mb.url u ON u.id=l.b AND u.address LIKE '%deezer.com/%'
             LEFT JOIN mb.link_type y ON y.id=l.type
             WHERE a.mbid=ANY($1) AND a.kind=2 AND a.sequence IS NOT NULL
             GROUP BY a.mbid,g.mbid",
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
