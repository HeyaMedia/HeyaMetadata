//! Shared ClickHouse search for the CLI, API and catalog pages. Match and
//! sort only indexed names and summaries. Fetch translations or artwork
//! separately for the selected page.
use super::lookup::{self, Hit};
use crate::{
    archive::{self, ClickHouse},
    musicbrainz::{Find, Mirror},
};
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

mod served_page;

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

// Index the longest uninterrupted word, then verify the punctuation-free
// spelling on just those candidates. Preserve newlines between aliases.
pub(crate) fn anchor(q: &str) -> &str {
    q.split(|c: char| !c.is_alphanumeric())
        .max_by_key(|s| s.chars().count())
        .unwrap_or_default()
}

pub(crate) fn fold(column: &str) -> String {
    format!(r"replaceRegexpAll(lowerUTF8({column}),'[^\\p{{L}}\\p{{N}}\\n]','')")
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
    // Saved names include normalized spellings. Provider IDs still need
    // an exact match, so never search for fragments in the ID list.
    if !key.is_empty() && key != q {
        matches.push_str(" OR (");
        if key.chars().nth(1).is_some() {
            matches.push_str("hasAllTokens(search_text,{key:String}) AND ");
        }
        matches.push_str("arrayExists(name->position(name,{key:String})>0,names))");
    }
    matches
}

pub(crate) fn relevance(q: &str) -> String {
    if q.is_empty() {
        return "0".into();
    }
    let key = lookup::name_key(q);
    let (title, names, prefix) = if !key.is_empty() && key != q {
        let title = fold("title");
        let aliases = fold("search_text");
        (
            format!(" OR {title}={{key:String}}"),
            format!(" OR has(splitByChar('\\n',{aliases}),{{key:String}})"),
            format!(" OR startsWith({title},{{key:String}})"),
        )
    } else {
        Default::default()
    };
    format!(
        "multiIf(lowerUTF8(title)={{q:String}}{title},0,
          has(splitByChar('\\n',search_text),{{q:String}}){names},1,
          startsWith(lowerUTF8(title),{{q:String}}){prefix},2,3)"
    )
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
    if super::served::ON {
        let found: Vec<(String, Uuid, Uuid)> = sqlx::query_as(
            "SELECT kind,mbid,entity_id FROM projection WHERE visible AND main AND mbid=ANY($1)",
        )
        .bind(ids.collect::<Vec<_>>())
        .fetch_all(super::served::pool()?)
        .await?;
        return Ok(found
            .into_iter()
            .map(|(kind, mbid, id)| ((kind, mbid), id))
            .collect());
    }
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

/// The kinds of our MusicBrainz copy that the catalogue lists.
const MIRRORED: [&str; 5] = ["artist", "release-group", "release", "recording", "work"];
/// Matches of our MusicBrainz copy that join the catalogue's own.
const MATCHES: i64 = 1000;

/// Rows from PostgreSQL, written into a ClickHouse query as a table.
fn rows(columns: &str, rows: impl Iterator<Item = serde_json::Value>) -> String {
    let names: Vec<_> = columns
        .split(',')
        .filter_map(|column| column.split(' ').next())
        .collect();
    let mut data = String::new();
    for row in rows {
        let row: serde_json::Map<_, _> = names
            .iter()
            .map(|name| name.to_string())
            .zip(row.as_array().cloned().unwrap_or_default())
            .collect();
        data.push_str(&serde_json::Value::Object(row).to_string());
        data.push('\n');
    }
    // ClickHouse cannot tell the columns of no rows from the data.
    if data.is_empty() {
        let empty: Vec<_> = columns
            .split(',')
            .filter_map(|column| column.split_once(' '))
            .map(|(name, kind)| format!("defaultValueOfTypeName('{kind}') AS {name}"))
            .collect();
        return format!("(SELECT {} LIMIT 0)", empty.join(","));
    }
    let data = data.replace('\\', "\\\\").replace('\'', "\\'");
    format!("format(JSONEachRow,'{columns}','{data}')")
}

/// How many artists the catalogue has, and their MusicBrainz IDs.
async fn saved_artists(db: &ClickHouse) -> Result<(i64, Vec<Uuid>)> {
    let text = db
        .query(
            "SELECT any(mbid) FROM heya_catalog WHERE deleted=0 AND kind='artist'
             GROUP BY entity_id FORMAT JSONCompactEachRow",
            &[],
            vec![],
        )
        .await?;
    let mut count = 0;
    let mut mbids = Vec::new();
    for line in text.lines() {
        let (mbid,): (Option<Uuid>,) = serde_json::from_str(line)?;
        count += 1;
        mbids.extend(mbid);
    }
    Ok((count, mbids))
}

#[derive(Default)]
pub(crate) struct Query<'a> {
    pub q: &'a str,
    /// Of our MusicBrainz copy, only the records whose title is `q`.
    pub titled: bool,
    pub kind: &'a str,
    pub kinds: &'a [&'a str],
    pub series: &'a [Uuid],
    pub company: Option<(&'a str, &'a str)>,
    pub language: &'a str,
    pub year: Option<i32>,
    pub group: &'a str,
    pub provider: &'a str,
    pub genre: &'a str,
    pub browse: bool,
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
    pub photo: String,
    #[serde(default)]
    relevance: i64,
    #[serde(default)]
    full_total: Option<i64>,
}

impl Query<'_> {
    pub(crate) async fn page(&self, db: &ClickHouse, mirror: Option<&Mirror>) -> Result<Page<Row>> {
        if super::served::ON {
            return self.served_page(super::served::pool()?, mirror).await;
        }
        let q = self.q.trim().to_lowercase();
        let key = lookup::name_key(self.q);
        let relevance = relevance(&q);
        let mirror_kind = if self.browse {
            String::from("artist")
        } else {
            self.kind.replace('_', "-")
        };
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
        let mirror_matches = self.genre.is_empty() && matches!(self.provider, "" | "musicbrainz");
        // Dates of artists come from the ranking of our MusicBrainz copy.
        let ranked = mirror.filter(|m| self.group == "music" && m.has("artist"));
        let music_browse = q.is_empty() && ranked.is_some() && mirror_matches;
        let music_order = music_browse && matches!(self.sort, "newest" | "oldest");
        let order = match self.sort {
            "newest" if music_order => "sort_date DESC,",
            "newest" => "nullIf(sort_date,'') DESC NULLS LAST,",
            "oldest" => "nullIf(sort_date,'') ASC NULLS LAST,",
            "votes" => "votes DESC,",
            "category" if self.group == "people" => "(photo='' AND provider_count=0),votes DESC,",
            "category" => {
                "multiIf(kind='movie',1,kind='tv',2,kind='anime',3,kind='artist',4,kind='person',5,6),"
            }
            _ => "",
        };
        // As text, IDs sort as they do in PostgreSQL, which pages the ranking.
        let tie = match (music_order, self.sort) {
            (true, "newest") => "toString(coalesce(musicbrainz,id)) DESC,kind,id",
            (true, "oldest") => "toString(coalesce(musicbrainz,id)),kind,id",
            _ if !q.is_empty() => {
                "lowerUTF8(title),kind,provider_count DESC,toString(coalesce(musicbrainz,id)),id"
            }
            _ => "lowerUTF8(title),kind,toString(coalesce(musicbrainz,id)),id",
        };
        // Alias resolution, date ranking and deduplication all read the same
        // matches. Evaluate them once per query. Very short terms can match
        // millions of rows, so keep those streaming.
        let reuse = q.chars().nth(2).is_some();
        let found = match mirror.filter(|_| !q.is_empty() && mirror_matches) {
            Some(mirror) => {
                let one = [mirror_kind.as_str()];
                let kinds: &[&str] = if self.browse {
                    &["artist"]
                } else {
                    match mirror_kind.as_str() {
                        "" => &MIRRORED,
                        kind if MIRRORED.contains(&kind) => &one,
                        _ => &[],
                    }
                };
                Some(
                    mirror
                        .find(&Find {
                            q: &q,
                            kinds,
                            exact: self.titled,
                            year: self.year,
                            limit: MATCHES,
                            ..Default::default()
                        })
                        .await?,
                )
            }
            None => None,
        };
        // The artists that the catalogue has, for their dates.
        let saved = match ranked {
            Some(_) => saved_artists(db).await?,
            None => (0, Vec::new()),
        };
        let results = if let Some(found) = found {
            let own = predicate.clone();
            predicate.push_str(" OR (kind,mbid) IN (SELECT mirror_kind,musicbrainz FROM named)");
            // That OR keeps the text index from narrowing anything, and every
            // saved name was read. Say first which records can match at all,
            // each half by itself: the condition above then reads only those.
            // Only worth it when `named` is read from memory again.
            if reuse {
                predicate = format!(
                    "({predicate}) AND entity_id IN (
                        SELECT entity_id FROM heya_catalog_docs WHERE {own}
                        UNION ALL SELECT entity_id FROM heya_catalog_docs
                        WHERE mbid IN (SELECT musicbrainz FROM named))"
                );
            }
            let materialize = if reuse { "MATERIALIZED" } else { "" };
            let rows = rows(
                "mirror_kind String,musicbrainz UUID,title String,date String,relevance Int64,latest String",
                found.iter().map(|m| {
                    json!([
                        m.kind().replace('-', "_"),
                        m.mbid,
                        m.title,
                        m.date,
                        m.rank,
                        m.latest
                    ])
                }),
            );
            format!("named AS {materialize} (SELECT * FROM {rows}),")
        } else {
            String::new()
        };

        // Local links may contain a future release followed by an older one.
        // Filter individual dates before taking the maximum. Check both the
        // artist's links and any saved releases that credit the artist.
        let local_dates = if self.group == "music" {
            "local_dates AS (
                SELECT if(kind='artist',entity_id,toUUIDOrNull(link.entity_id)) AS artist,
                       max(if(kind='artist',link.date,date)) AS latest
                FROM heya_catalog_docs
                ARRAY JOIN JSONExtract(links,'Array(Tuple(entity_id String, relation String, date String))') AS link
                PREWHERE kind IN ('artist','release_group','release') AND deleted=0
                  AND token IN (SELECT token FROM heya_visible FINAL)
                WHERE if(kind='artist',link.relation IN ('release_group','release','store_release'),link.relation='artist_credit')
                  AND match(if(kind='artist',link.date,date),'^[0-9]{4}(-[0-9]{2}){0,2}$')
                  AND if(kind='artist',link.date,date)<=toString(toDate(now('UTC')))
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
            if let Some(mirror) = ranked {
                let dates = mirror.latest(&saved.1).await?;
                let dates = rows(
                    "mbid UUID,latest String",
                    dates.iter().map(|(mbid, latest)| json!([mbid, latest])),
                );
                joins.push_str(&format!(
                    " LEFT ANY JOIN (SELECT mbid,latest FROM {dates}) m
                      ON c.kind='artist' AND c.musicbrainz=m.mbid"
                ));
                sort_date = "if(c.kind='artist',greatest(l.latest,m.latest),c.date)".to_owned();
            }
        }

        let mut sources = "SELECT *,'' AS photo FROM saved".to_owned();
        let mut total = None;
        let mut page_offset = "{offset:UInt64}".to_owned();
        if let (Some(mirror), true) = (ranked, music_browse) {
            // At most this many saved rows can precede the requested page.
            // The ranking skips the rest of the offset before the two merge.
            // With these filters, saved rows are not only artists.
            let before = if self.provider.is_empty() && self.kinds.is_empty() {
                self.offset.min(saved.0)
            } else {
                self.offset
            };
            let (unsaved, artists) = mirror
                .ranked(
                    self.sort,
                    &saved.1,
                    self.limit + before,
                    self.offset - before,
                )
                .await?;
            let artists = rows(
                "mbid UUID,title String,latest String",
                artists.iter().map(|a| json!([a.mbid, a.title, a.latest])),
            );
            sources.push_str(&format!(
                " UNION ALL SELECT NULL AS id,'artist' AS kind,mbid AS musicbrainz,
                       title,'' AS language,'' AS date,latest AS sort_date,1 AS provider_count,
                       0 AS votes,0 AS relevance, '' AS photo
                  FROM {artists}"
            ));
            page_offset = before.to_string();
            total = Some(format!(
                "{unsaved} + toInt64((SELECT count() FROM catalog_rows)) AS full_total"
            ));
        } else if !results.is_empty() {
            let date_select = if ranked.is_some() {
                "if(n.mirror_kind='artist',n.latest,n.date)"
            } else {
                "n.date"
            };
            sources.push_str(&format!(
                " UNION ALL SELECT NULL AS id,n.mirror_kind AS kind,n.musicbrainz,n.title,
                    '' AS language,n.date,{date_select} AS sort_date,1 AS provider_count,0 AS votes,n.relevance, '' AS photo
                  FROM named n
                  WHERE (n.mirror_kind,n.musicbrainz) NOT IN (
                     SELECT kind,musicbrainz FROM catalog_rows WHERE musicbrainz IS NOT NULL)"
            ));
        }
        if self.browse
            && self.genre.is_empty()
            && self.provider.is_empty()
            && (matches!(self.group, "people" | "collections")
                || (self.group.is_empty() && !q.is_empty()))
        {
            sources.push_str(include_str!("search_credits.sql"));
        }
        let count = total.map_or_else(String::new, |total| format!(",{total}"));
        let share_catalog = music_browse || (reuse && !results.is_empty());
        let materialize = if share_catalog { "MATERIALIZED" } else { "" };
        let settings = if music_browse {
            "max_threads=2,enable_materialized_cte=1"
        } else if reuse && !results.is_empty() {
            "exact_rows_before_limit=1,enable_materialized_cte=1"
        } else {
            "exact_rows_before_limit=1"
        };
        let sql = format!(
            "WITH {results} {local_dates} editions AS (
                SELECT entity_id AS id,kind,mbid AS musicbrainz,title,language,date,
                   length(providers) AS provider_count,votes,
                   {relevance} AS relevance
                FROM heya_catalog
                WHERE deleted=0 AND ({predicate})
                  AND ({{kind:String}}='' OR kind={{kind:String}})
                  AND ({{kinds:String}}='' OR has(splitByChar(',',{{kinds:String}}),kind))
                  AND ({{company_kind:String}}='' OR arrayExists(c->c.1={{company_kind:String}} AND c.2={{company_id:String}},companies))
                  AND ({{year:String}}='' OR left(date,4)={{year:String}})
                  AND ({{provider:String}}='' OR has(providers,{{provider:String}}))
                  AND ({{genre:String}}='' OR arrayExists(g->lowerUTF8(g)={{genre:String}},genres))
                  AND ({{q:String}}<>'' OR {{provider:String}}<>'' OR {{kinds:String}}<>'' OR kind IN ('movie','tv','anime','artist','person','collection','book','audiobook'))
                  AND ({{group:String}}='' OR {{group:String}}=multiIf(kind='movie','movies',kind='collection','collections',
                    kind IN ('tv','season','episode'),'tv',kind IN ('anime','anime_season','anime_episode'),'anime',
                    kind IN ('book','audiobook'),'books',kind='person','people','music'))
                ORDER BY entity_id,language!={{lang:String}},language!='und',language!='en-US',language
                LIMIT 1 BY entity_id
             ), catalog_rows AS {materialize} (
                SELECT * FROM editions ORDER BY provider_count DESC,relevance,id
                LIMIT 1 BY kind,isNull(musicbrainz),coalesce(musicbrainz,id)
             ), saved AS (
                SELECT c.id AS id,c.kind AS kind,c.musicbrainz AS musicbrainz,c.title AS title,
                    c.language AS language,c.date AS date,{sort_date} AS sort_date,
                    c.provider_count AS provider_count,c.votes AS votes,c.relevance AS relevance
                FROM catalog_rows c {joins}
             )
             SELECT id,kind,musicbrainz,title,language,date,sort_date,provider_count AS providers,photo,relevance{count}
             FROM ({sources})
             ORDER BY relevance,{order} {tie}
             LIMIT {{limit:UInt64}} OFFSET {page_offset}
             SETTINGS {settings},output_format_json_quote_64bit_integers=0 FORMAT JSON"
        );
        let data = db
            .query_long(
                &sql,
                &[
                    ("q", &param(&q)),
                    ("key", &key),
                    ("anchor", anchor(&q)),
                    ("kind", &param(self.kind)),
                    ("kinds", &self.kinds.join(",")),
                    ("company_kind", self.company.unwrap_or_default().0),
                    ("company_id", self.company.unwrap_or_default().1),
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
        if super::served::ON {
            self.translate(&mut results).await?;
        } else {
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
                        WHERE deleted=0 AND {ids} FORMAT JSONCompactEachRow"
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
                        && !super::store::keeps_name(
                            &hit.kind,
                            self.language,
                            &hit.title,
                            title["source"].as_str().unwrap_or_default(),
                        )
                    {
                        hit.title = text.into();
                    }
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
                exact: h.relevance <= 1,
                id: h
                    .id
                    .or_else(|| linked.get(&(h.kind.clone(), h.musicbrainz?)).copied())
                    .or_else(|| (h.kind == "artist").then_some(h.musicbrainz).flatten()),
                musicbrainz: h.musicbrainz,
                kind: h.kind,
                title: h.title,
                date: (!h.date.is_empty()).then_some(h.date),
                ..Default::default()
            })
            .collect())
    }
}

impl Query<'_> {
    /// The titles of the hits in the language asked for, in one statement.
    async fn translate(&self, results: &mut [Row]) -> Result<()> {
        let editions: Vec<(Uuid, String)> = results
            .iter()
            .filter(|h| h.language != self.language)
            .filter_map(Row::edition)
            .map(|(id, language)| (id, language.to_owned()))
            .collect();
        if editions.is_empty() {
            return Ok(());
        }
        let rows = super::served::read::titles(&editions).await?;
        for hit in results {
            if hit.language == self.language {
                continue;
            }
            let variants: serde_json::Map<_, _> = rows
                .iter()
                .filter(|r| Some(r.entity_id) == hit.id && r.language == hit.language)
                .map(|r| {
                    let value = json!({"title": {"value": r.title, "source": r.source}});
                    (r.tag.clone(), value)
                })
                .collect();
            if let Some(title) = archive::catalog::localized_text(
                &serde_json::Value::Object(variants),
                self.language,
                "title",
            ) && let Some(text) = title["value"].as_str()
                && !super::store::keeps_name(
                    &hit.kind,
                    self.language,
                    &hit.title,
                    title["source"].as_str().unwrap_or_default(),
                )
            {
                hit.title = text.into();
            }
        }
        Ok(())
    }
}

/// A page contains at most one language per Heya ID. Mirror-only hits have
/// no edition, so never use their MusicBrainz IDs to fetch Heya content.
impl Row {
    pub(crate) fn edition(&self) -> Option<(Uuid, &str)> {
        (!self.language.is_empty()).then_some((self.id?, &self.language))
    }
}

/// A condition that selects these editions, or nothing for no rows. The IDs
/// are repeated on their own, so that ClickHouse can use them to find the
/// published versions too.
pub(crate) fn editions<'a>(rows: impl Iterator<Item = (Uuid, &'a str)>) -> String {
    let (ids, pairs): (Vec<_>, Vec<_>) = rows
        .map(|(id, lang)| {
            (
                format!("'{id}'"),
                format!("('{id}',unhex('{}'))", hex::encode(lang)),
            )
        })
        .unzip();
    if ids.is_empty() {
        return String::new();
    }
    format!(
        "entity_id IN ({}) AND (entity_id,language) IN ({})",
        ids.join(","),
        pairs.join(",")
    )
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
    find(pool, query, kind, language, year, limit, offset, false).await
}

/// As `all` for an artist, for a caller that takes only a hit titled with the
/// name. The mirror then looks the name up and does not scan for it.
pub(crate) async fn titled_artists(pool: &PgPool, name: &str, language: &str) -> Result<Vec<Hit>> {
    find(pool, name, Some("artist"), language, None, 20, 0, true).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn find(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    language: &str,
    year: Option<i32>,
    limit: i64,
    offset: i64,
    titled: bool,
) -> Result<Vec<Hit>> {
    if !archive::catalog_enabled()
        || kind.is_some_and(|k| {
            !matches!(
                k,
                "artist" | "release_group" | "release" | "recording" | "work"
            )
        })
    {
        let mut hits = lookup::search(pool, query, kind, language, year, limit, offset).await?;
        if offset == 0 {
            super::found::extend(pool, &mut hits, query, kind, year, limit).await?;
        }
        return Ok(hits);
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
    let mut hits = Query {
        q: query,
        titled,
        series: &aliases,
        kind: kind.unwrap_or_default(),
        language,
        year,
        limit,
        offset,
        ..Default::default()
    }
    .hits(Mirror::published(pool).await?.as_ref())
    .await?;
    if offset == 0 {
        super::found::extend(pool, &mut hits, query, kind, year, limit).await?;
    }
    Ok(hits)
}
