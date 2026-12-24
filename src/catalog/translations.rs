//! TVDB names the episodes of a series in its original language. One request
//! per page adds another language. Each page is its own source, so the shared
//! provider limits apply. The names are stored with the episodes.
use super::model::*;
use crate::{movies::SourceKey, sources};
use anyhow::Result;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(super) const PART: &str = "/episodes/";
// TVDB returns this many episodes on a full page.
const PAGE: usize = 500;
const LANGUAGES: [(&str, &str); 14] = [
    ("en", "eng"),
    ("ja", "jpn"),
    ("da", "dan"),
    ("fr", "fra"),
    ("de", "deu"),
    ("es", "spa"),
    ("it", "ita"),
    ("ko", "kor"),
    ("pt", "por"),
    ("nl", "nld"),
    ("sv", "swe"),
    ("fi", "fin"),
    ("pl", "pol"),
    ("ru", "rus"),
];

fn code(language: &str) -> Option<&'static str> {
    let short = language.split('-').next()?;
    LANGUAGES.iter().find(|l| l.0 == short).map(|l| l.1)
}

pub(crate) fn is_page(external: &str) -> bool {
    external.contains(PART)
}

/// The request path of a page: series, language and page number.
pub(crate) fn address(external: &str) -> Option<(&str, &str, u32)> {
    let (series, rest) = external.split_once(PART)?;
    let (language, page) = rest.split_once('/')?;
    (super::lookup::positive(series) && LANGUAGES.iter().any(|l| l.1 == language)).then_some(())?;
    Some((series, language, page.parse().ok()?))
}

pub(super) fn parse(key: &SourceKey, data: &Value) -> Option<Facts> {
    let (series, _, _) = address(&key.external)?;
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), series.into());
    for episode in data["data"]["episodes"].as_array()? {
        if episode["seriesId"]
            .as_u64()
            .map(|n| n.to_string())
            .as_deref()
            != Some(series)
        {
            continue;
        }
        let Some(id) = episode["id"].as_u64() else {
            continue;
        };
        let text = |field: &str| {
            episode[field]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        facts.links.push(Link {
            relation: "translation".into(),
            title: text("name").unwrap_or_default(),
            overview: text("overview"),
            target: Some(Reference {
                kind: "episode".into(),
                scheme: "tvdb".into(),
                value: id.to_string(),
            }),
            ..Default::default()
        });
    }
    Some(facts)
}

/// Ask for the translated names of the series behind these episodes and
/// seasons. Episodes that have an answer of their own are left out.
/// Ask for them after the answer to the reader.
pub(crate) fn request_later(pool: &PgPool, ids: &[Uuid], language: &str) {
    if code(language).is_none() {
        return;
    }
    let (pool, ids, language) = (pool.clone(), ids.to_vec(), language.to_owned());
    tokio::spawn(async move {
        if let Err(error) = request(&pool, &ids, &language).await {
            tracing::warn!(%error, "could not request episode translations");
        }
    });
}

async fn request(pool: &PgPool, ids: &[Uuid], language: &str) -> Result<()> {
    let Some(code) = code(language) else {
        return Ok(());
    };
    let series: Vec<(i32, bool, String)> = sqlx::query_as(concat!(
        "WITH wanted AS (SELECT id FROM items WHERE uuid=ANY($1) AND kind IN ('episode','season')),
         shows_of AS (
           SELECT s.show_id FROM wanted w JOIN episodes e ON e.item_id=w.id
             JOIN seasons s ON s.item_id=e.season_id
             WHERE NOT EXISTS (SELECT FROM sources o WHERE o.item_id=w.id)
           UNION SELECT s.show_id FROM wanted w JOIN seasons s ON s.item_id=w.id)
         SELECT sh.item_id,sh.anime,x.value FROM shows_of o JOIN shows sh ON sh.item_id=o.show_id
           JOIN external_ids x ON x.item_id=sh.item_id AND x.kind='show' AND x.provider='tvdb'
         WHERE EXISTS (SELECT FROM sources t WHERE t.item_id=sh.item_id AND t.provider='tvdb'
           AND ",
        crate::sources::has_answer!("t"),
        ")"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    if series.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (show, anime, tvdb) in series {
        let section = if anime { "anime" } else { "tv" };
        let page = format!("{tvdb}{PART}{code}/0");
        sources::request(&mut tx, Some(show), "tvdb", section, &page, language).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A full page means that the series has another one.
pub(super) async fn following(
    tx: &mut Transaction<'_, Postgres>,
    source_id: i32,
    show: i32,
    facts: &Facts,
) -> Result<()> {
    if facts.links.len() < PAGE {
        return Ok(());
    }
    let address_of: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.section,s.key,t.code FROM sources s LEFT JOIN terms t ON t.id=s.language_id
         WHERE s.id=$1",
    )
    .bind(source_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((section, key, language)) = address_of else {
        return Ok(());
    };
    if let Some((series, code, page)) = address(&key)
        && page < 20
    {
        let next = format!("{series}{PART}{code}/{}", page + 1);
        let language = language.as_deref().unwrap_or("und");
        sources::request(tx, Some(show), "tvdb", &section, &next, language).await?;
    }
    Ok(())
}
