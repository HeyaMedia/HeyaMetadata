//! Shared ClickHouse search for the CLI, API and catalog pages. Match and
//! sort only indexed names and summaries. Fetch translations or artwork
//! separately for the selected page.
use super::lookup::{self, Hit};
use crate::{
    archive::{self, ClickHouse},
    musicbrainz::Mirror,
};
use anyhow::Result;
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Deserialize)]
pub(crate) struct Page<T> {
    pub data: Vec<T>,
    #[serde(default, rename = "rows_before_limit_at_least")]
    pub total: i64,
}

// ClickHouse parses HTTP query parameters in escaped format.
pub(crate) fn param(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

// The ngram index supplies candidate rows. Check contiguous text too, since
// the same token pairs can occur in a different order or in different names.
pub(crate) fn substring(q: &str) -> &'static str {
    if q.chars().nth(1).is_some() {
        "hasAllTokens(search_text,{q:String}) AND position(search_text,{q:String})>0"
    } else {
        "position(search_text,{q:String})>0"
    }
}

fn names_predicate(q: &str, key: &str) -> String {
    if q.is_empty() {
        return "1".into();
    }
    let mut matches = format!(
        "({} AND (has(splitByChar('\\n',search_text),{{q:String}})
           OR arrayExists(name->position(name,{{q:String}})>0,names)))",
        substring(q)
    );
    if !key.is_empty() && key != q {
        if key.chars().nth(1).is_some() {
            matches.push_str(
                " OR (hasAllTokens(search_text,{key:String}) AND has(names,{key:String}))",
            );
        } else {
            matches.push_str(" OR has(names,{key:String})");
        }
    }
    matches
}

pub(crate) async fn series_aliases(pool: &PgPool, q: &str) -> Result<Vec<Uuid>> {
    Ok(super::anime::titles::find(pool, q)
        .await?
        .into_iter()
        .flat_map(|t| t.series)
        .collect())
}

/// Only look up identities for the selected page. A current mirror alias may
/// match even when a saved record has an older name or a different language.
pub(crate) async fn identities(
    db: &ClickHouse,
    ids: impl Iterator<Item = Uuid>,
) -> Result<HashMap<(String, Uuid), Uuid>> {
    let keys = ids
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",");
    let mut result = HashMap::new();
    if !keys.is_empty() {
        let sql = format!(
            "SELECT kind,mbid,entity_id FROM heya_catalog
             WHERE deleted=0 AND mbid IN ({keys}) GROUP BY kind,mbid,entity_id FORMAT JSONCompactEachRow"
        );
        let response = db.query(&sql, &[], vec![]).await?;
        for line in response.lines() {
            let (kind, mbid, id) = serde_json::from_str(line)?;
            result.insert((kind, mbid), id);
        }
    }
    Ok(result)
}

#[derive(Default)]
pub(crate) struct Query<'a> {
    pub q: &'a str,
    pub kind: &'a str,
    pub kinds: &'a [&'a str],
    pub series: &'a [Uuid],
    pub company: Option<(&'a str, &'a str)>,
    pub language: &'a str,
    pub year: Option<i32>,
    pub group: &'a str,
    pub provider: &'a str,
    pub genre: &'a str,
    pub include_directory_kinds: bool,
    pub sort: &'a str,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Row {
    pub id: Option<Uuid>,
    pub kind: String,
    pub musicbrainz: Option<Uuid>,
    pub title: String,
    pub language: String,
    pub date: String,
    pub sort_date: String,
    pub providers: i64,
    #[serde(default)]
    full_total: Option<i64>,
}

impl Query<'_> {
    pub(crate) async fn page(&self, db: &ClickHouse, mirror: Option<&Mirror>) -> Result<Page<Row>> {
        let q = self.q.trim().to_lowercase();
        let key = lookup::name_key(self.q);
        let mut predicate = names_predicate(&q, &key);
        if !self.series.is_empty() {
            let ids = self
                .series
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(",");
            predicate.push_str(&format!(" OR entity_id IN ({ids})"));
        }
        let rank = if self.group == "music" {
            match mirror.filter(|mirror| mirror.has("artist")) {
                Some(mirror) => Some(mirror.rank().await?),
                None => None,
            }
        } else {
            None
        };
        let dates = rank.as_ref().map(|rank| rank.rows());
        let mirror_matches = self.genre.is_empty() && matches!(self.provider, "" | "musicbrainz");
        let music_browse = q.is_empty() && rank.is_some() && mirror_matches;
        let music_order = music_browse && matches!(self.sort, "newest" | "oldest");
        let order = match self.sort {
            "newest" if music_order => "sort_date DESC,",
            "newest" => "nullIf(sort_date,'') DESC NULLS LAST,",
            "oldest" => "nullIf(sort_date,'') ASC NULLS LAST,",
            "votes" => "votes DESC,",
            "category" => {
                "multiIf(kind='movie',1,kind='tv',2,kind='anime',3,kind='artist',4,kind='person',5,6),"
            }
            _ => "",
        };
        let tie = match (music_order, self.sort) {
            (true, "newest") => "coalesce(musicbrainz,id) DESC,kind,id",
            (true, "oldest") => "coalesce(musicbrainz,id),kind,id",
            _ if !q.is_empty() => {
                "lowerUTF8(title),kind,provider_count DESC,coalesce(musicbrainz,id),id"
            }
            _ => "lowerUTF8(title),kind,coalesce(musicbrainz,id),id",
        };
        // Alias resolution, date ranking and deduplication all read the same
        // matches. Evaluate them once per query. Very short terms can match
        // millions of rows, so keep those streaming.
        let reuse = q.chars().nth(2).is_some();
        let results = if let Some(mirror) = mirror.filter(|_| !q.is_empty() && mirror_matches) {
            predicate.push_str(" OR (kind,mbid) IN (SELECT mirror_kind,musicbrainz FROM named)");
            let kinds = if self.include_directory_kinds {
                ""
            } else {
                "AND kind IN ('artist','release-group','release','recording','work')"
            };
            let materialize = if reuse { "MATERIALIZED" } else { "" };
            format!(
                "named AS {materialize} (
                    SELECT replaceAll(kind,'-','_') AS mirror_kind,mbid AS musicbrainz,
                           title,date,
                           multiIf(lowerUTF8(title)={{q:String}},0,
                               has(splitByChar('\\n',search_text),{{q:String}}),1,
                               startsWith(lowerUTF8(title),{{q:String}}),2,3) AS relevance
                    {}
                    {kinds}
                    AND ({{year:String}}='' OR left(date,4)={{year:String}})
                ),",
                mirror.matching_names(&q)
            )
        } else {
            String::new()
        };

        // Local links may contain a future release followed by an older one.
        // Filter individual dates before taking the maximum. Check both the
        // artist's links and any saved releases that credit the artist.
        let local_dates = if self.group == "music" {
            "local_dates AS (
                SELECT artist,max(date) AS latest FROM (
                    SELECT entity_id AS artist,JSONExtractString(link,'date') AS date
                    FROM heya_catalog ARRAY JOIN JSONExtractArrayRaw(links) AS link
                    WHERE deleted=0 AND kind='artist'
                      AND JSONExtractString(link,'relation') IN ('release_group','release','store_release')
                    UNION ALL
                    SELECT toUUIDOrNull(JSONExtractString(link,'entity_id')) AS artist,date
                    FROM heya_catalog ARRAY JOIN JSONExtractArrayRaw(links) AS link
                    WHERE deleted=0 AND kind IN ('release_group','release')
                      AND JSONExtractString(link,'relation')='artist_credit'
                )
                WHERE match(date,'^[0-9]{4}(-[0-9]{2}){0,2}$') AND date<=toString(toDate(now('UTC')))
                GROUP BY artist
             ),"
        } else {
            ""
        };
        let mut joins = String::new();
        let mut sort_date = "c.date".to_owned();
        if self.group == "music" {
            joins.push_str(" LEFT ANY JOIN local_dates l ON c.id=l.artist");
            sort_date = "if(c.kind='artist',l.latest,c.date)".to_owned();
            if let Some(dates) = &dates {
                joins.push_str(&format!(
                    " LEFT ANY JOIN (SELECT mbid,latest {dates}
                        AND mbid IN (SELECT musicbrainz FROM catalog_rows WHERE kind='artist')) m
                      ON c.kind='artist' AND c.musicbrainz=m.mbid"
                ));
                sort_date = "if(c.kind='artist',greatest(l.latest,m.latest),c.date)".to_owned();
            }
        }

        let mut sources = "SELECT * FROM saved".to_owned();
        let mut total = None;
        let mut paging = String::new();
        let mut page_offset = "{offset:UInt64}";
        if let (Some(mirror), Some(rank), true) = (mirror, &rank, music_browse) {
            let dated = dates.as_deref().unwrap_or_default();
            let mirror_order = match self.sort {
                "newest" => "latest DESC,mbid DESC",
                "oldest" => "if(latest='','9999-99-99',latest),mbid",
                _ => "lowerUTF8(title),mbid",
            };
            sources.push_str(&format!(
                " UNION ALL SELECT NULL AS id,'artist' AS kind,mbid AS musicbrainz,
                       title,'' AS language,'' AS date,latest AS sort_date,1 AS provider_count,
                       0 AS votes,0 AS relevance
                  FROM (SELECT mbid,title,latest {dated}
                  AND mbid NOT IN (SELECT musicbrainz FROM catalog_rows WHERE kind='artist' AND musicbrainz IS NOT NULL)
                  ORDER BY {mirror_order}
                  LIMIT ({{limit:UInt64}}+page_offset) OFFSET ({{offset:UInt64}}-page_offset))"
            ));
            // At most local_count saved rows can precede the requested page.
            // Skip the earlier mirror rows in primary-key order before merging.
            paging = ", (SELECT count() FROM catalog_rows) AS local_count,
                      least(local_count,{offset:UInt64}) AS page_offset"
                .to_owned();
            page_offset = "page_offset";
            total = Some(format!(
                "{} + toInt64(local_count) - toInt64(({})) AS full_total",
                rank.total,
                mirror.artist_identity_count()
            ));
        } else if !results.is_empty() {
            let (date_select, date_join) = if let Some(dates) = &dates {
                (
                    "if(n.mirror_kind='artist',m.latest,n.date)",
                    format!(" LEFT ANY JOIN (SELECT mbid,latest {dates}
                              AND mbid IN (SELECT musicbrainz FROM named WHERE mirror_kind='artist')) m
                              ON n.mirror_kind='artist' AND n.musicbrainz=m.mbid"),
                )
            } else {
                ("n.date", String::new())
            };
            sources.push_str(&format!(
                " UNION ALL SELECT NULL AS id,n.mirror_kind AS kind,n.musicbrainz,n.title,
                    '' AS language,n.date,{date_select} AS sort_date,1 AS provider_count,0 AS votes,n.relevance
                  FROM named n {date_join}
                  WHERE (n.mirror_kind,n.musicbrainz) NOT IN (
                     SELECT kind,musicbrainz FROM catalog_rows WHERE musicbrainz IS NOT NULL)"
            ));
        }
        let count = total.map_or_else(String::new, |total| format!(",{total}"));
        let settings = if music_browse {
            "max_threads=2"
        } else if reuse && !results.is_empty() {
            "exact_rows_before_limit=1,enable_materialized_cte=1"
        } else {
            "exact_rows_before_limit=1"
        };
        let sql = format!(
            "WITH {results} {local_dates} editions AS (
                SELECT entity_id AS id,kind,mbid AS musicbrainz,title,language,date,
                   length(providers) AS provider_count,votes,
                   multiIf({{q:String}}='',0,lowerUTF8(title)={{q:String}},0,
                       has(splitByChar('\\n',search_text),{{q:String}}) OR has(names,{{key:String}}),1,
                       startsWith(lowerUTF8(title),{{q:String}}),2,3) AS relevance
                FROM heya_catalog
                WHERE deleted=0 AND ({predicate})
                  AND ({{kind:String}}='' OR kind={{kind:String}})
                  AND ({{kinds:String}}='' OR has(splitByChar(',',{{kinds:String}}),kind))
                  AND ({{company_kind:String}}='' OR arrayExists(c->c.1={{company_kind:String}} AND c.2={{company_id:String}},companies))
                  AND ({{year:String}}='' OR left(date,4)={{year:String}})
                  AND ({{provider:String}}='' OR has(providers,{{provider:String}}))
                  AND ({{genre:String}}='' OR arrayExists(g->lowerUTF8(g)={{genre:String}},genres))
                  AND ({{q:String}}<>'' OR {{provider:String}}<>'' OR {{kinds:String}}<>'' OR kind IN ('movie','tv','anime','artist','person','collection'))
                  AND ({{group:String}}='' OR {{group:String}}=multiIf(kind='movie','movies',kind='collection','collections',
                    kind IN ('tv','season','episode'),'tv',kind IN ('anime','anime_season','anime_episode'),'anime',
                    kind='person','people','music'))
                ORDER BY entity_id,language!={{lang:String}},language!='und',language!='en-US',language
                LIMIT 1 BY entity_id
             ), catalog_rows AS (
                SELECT * FROM editions ORDER BY provider_count DESC,relevance,id
                LIMIT 1 BY kind,isNull(musicbrainz),coalesce(musicbrainz,id)
             ), saved AS (
                SELECT c.id AS id,c.kind AS kind,c.musicbrainz AS musicbrainz,c.title AS title,
                    c.language AS language,c.date AS date,{sort_date} AS sort_date,
                    c.provider_count AS provider_count,c.votes AS votes,c.relevance AS relevance
                FROM catalog_rows c {joins}
             ) {paging}
             SELECT id,kind,musicbrainz,title,language,date,sort_date,provider_count AS providers{count}
             FROM ({sources})
             ORDER BY relevance,{order} {tie}
             LIMIT {{limit:UInt64}} OFFSET {page_offset}
             SETTINGS {settings},output_format_json_quote_64bit_integers=0 FORMAT JSON"
        );
        let data = db
            .query(
                &sql,
                &[
                    ("q", &param(&q)),
                    ("key", &key),
                    ("kind", &param(self.kind)),
                    ("kinds", &self.kinds.join(",")),
                    ("company_kind", self.company.unwrap_or_default().0),
                    ("company_id", self.company.unwrap_or_default().1),
                    ("mb_kind", &param(&self.kind.replace('_', "-"))),
                    ("lang", self.language),
                    (
                        "year",
                        &self.year.map(|s| s.to_string()).unwrap_or_default(),
                    ),
                    ("group", self.group),
                    ("provider", &param(self.provider)),
                    ("genre", &param(&self.genre.to_lowercase())),
                    ("limit", &self.limit.to_string()),
                    ("offset", &self.offset.to_string()),
                ],
                vec![],
            )
            .await?;
        let mut page: Page<Row> = serde_json::from_str(&data)?;
        if let Some(total) = page.data.first().and_then(|row| row.full_total) {
            page.total = total;
        }
        Ok(page)
    }

    pub(super) async fn hits(&self, mirror: Option<&Mirror>) -> Result<Vec<Hit>> {
        let db = ClickHouse::connect()?;
        let mut results = self.page(&db, mirror).await?.data;
        let ids = editions(
            results
                .iter()
                .filter(|h| h.language != self.language)
                .filter_map(Row::edition),
        );
        if !ids.is_empty() {
            let response = db
                .query(
                    &format!(
                        "SELECT entity_id,language,localized FROM heya_catalog
                    WHERE deleted=0 AND (entity_id,language) IN ({ids}) FORMAT JSONCompactEachRow"
                    ),
                    &[],
                    vec![],
                )
                .await?;
            for line in response.lines() {
                let (id, lang, raw): (Uuid, String, String) = serde_json::from_str(line)?;
                if let Some(title) = archive::catalog::localized_text(
                    &serde_json::from_str(&raw)?,
                    self.language,
                    "title",
                ) && let Some(text) = title["value"].as_str()
                    && let Some(hit) = results
                        .iter_mut()
                        .find(|h| h.id == Some(id) && h.language == lang)
                {
                    hit.title = text.into();
                }
            }
        }
        let linked = identities(
            &db,
            results
                .iter()
                .filter(|h| h.id.is_none())
                .filter_map(|h| h.musicbrainz),
        )
        .await?;
        Ok(results
            .into_iter()
            .map(|h| Hit {
                id: h
                    .id
                    .or_else(|| linked.get(&(h.kind.clone(), h.musicbrainz?)).copied())
                    .or_else(|| (h.kind == "artist").then_some(h.musicbrainz).flatten()),
                musicbrainz: h.musicbrainz,
                kind: h.kind,
                title: h.title,
                date: (!h.date.is_empty()).then_some(h.date),
                candidate: None,
            })
            .collect())
    }
}

/// A page contains at most one language per Heya ID. Mirror-only hits have
/// no edition, so never use their MusicBrainz IDs to fetch Heya content.
impl Row {
    pub(crate) fn edition(&self) -> Option<(Uuid, &str)> {
        Some((self.id?, &self.language))
    }
}

pub(crate) fn editions<'a>(rows: impl Iterator<Item = (Uuid, &'a str)>) -> String {
    rows.map(|(id, lang)| format!("('{id}',unhex('{}'))", hex::encode(lang)))
        .collect::<Vec<_>>()
        .join(",")
}

/// The read-only search endpoints can report mirror identities. Discovery
/// and lookup only return catalog records a client can select immediately.
pub async fn all(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    language: &str,
    year: Option<i32>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Hit>> {
    if !archive::catalog_enabled()
        || kind.is_some_and(|k| {
            !matches!(
                k,
                "artist" | "release_group" | "release" | "recording" | "work"
            )
        })
    {
        return lookup::search(pool, query, kind, language, year, limit, offset).await;
    }
    if query.trim().is_empty()
        || query.len() > 256
        || !(1..=100).contains(&limit)
        || !(0..=10000).contains(&offset)
    {
        return Ok(vec![]);
    }
    let aliases = if kind.is_none() {
        series_aliases(pool, query).await?
    } else {
        Vec::new()
    };
    Query {
        q: query,
        series: &aliases,
        kind: kind.unwrap_or_default(),
        language,
        year,
        limit,
        offset,
        ..Default::default()
    }
    .hits(Mirror::published().await?.as_ref())
    .await
}
