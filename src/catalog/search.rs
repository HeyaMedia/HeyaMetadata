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
    pub sort: &'a str,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Deserialize)]
pub(crate) struct Row {
    pub id: Option<Uuid>,
    pub kind: String,
    pub musicbrainz: Option<Uuid>,
    pub title: String,
    pub language: String,
    pub date: String,
    pub sort_date: String,
    pub providers: i64,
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
        let mut sources = "SELECT * FROM saved".to_owned();
        if let Some(mirror) = mirror {
            // Exclude only exact, typed MusicBrainz identities that already
            // matched in Heya. Do this before pagination, never by title.
            sources.push_str(&format!(
                " UNION ALL SELECT NULL AS id,replaceAll(kind,'-','_') AS catalog_kind,
                    mbid AS musicbrainz,title,'' AS language,date,date AS sort_date,1 AS providers,0 AS votes,
                    multiIf(lowerUTF8(title)={{q:String}},0,
                        has(splitByChar('\\n',search_text),{{q:String}}),1,
                        startsWith(lowerUTF8(title),{{q:String}}),2,3) AS relevance
                 {}
                 AND kind IN ('artist','release-group','release','recording','work')
                 AND ({{year:String}}='' OR left(date,4)={{year:String}})
                 AND (catalog_kind,mbid) NOT IN (
                     SELECT kind,musicbrainz FROM saved WHERE musicbrainz IS NOT NULL)",
                mirror.matching_names(&q)
            ));
        }
        let order = match self.sort {
            "newest" => "nullIf(sort_date,'') DESC NULLS LAST,",
            "oldest" => "nullIf(sort_date,'') ASC NULLS LAST,",
            "votes" => "votes DESC,",
            "category" => {
                "multiIf(kind='movie',1,kind='tv',2,kind='anime',3,kind='artist',4,kind='person',5,6),"
            }
            _ => "",
        };
        let sql = format!(
            "WITH saved AS (
                SELECT entity_id AS id,kind,mbid AS musicbrainz,title,language,date,
                   if({{group:String}}='music' AND kind='artist',latest_release,date) AS sort_date,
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
             )
             SELECT id,kind,musicbrainz,title,language,date,sort_date,provider_count AS providers
             FROM ({sources})
             ORDER BY relevance,{order} isNull(id),lowerUTF8(title),kind,id,musicbrainz
             LIMIT {{limit:UInt64}} OFFSET {{offset:UInt64}}
             SETTINGS exact_rows_before_limit=1,output_format_json_quote_64bit_integers=0 FORMAT JSON"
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
        Ok(serde_json::from_str(&data)?)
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
                    .or_else(|| linked.get(&(h.kind.clone(), h.musicbrainz?)).copied()),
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
