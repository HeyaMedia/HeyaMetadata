//! TVDB names the episodes of a series in its original language. One request
//! per page adds another language. Each page is its own source, so the shared
//! provider limits apply. Episode records get it as a language variant.
use super::{Tx, enrichment::ENRICHMENT, model::*, store};
use crate::{archive, movies::SourceKey};
use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;
use sqlx::types::Json;
use std::collections::BTreeMap;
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

// The worker dispatches deferred sources within the provider budget.
async fn queue<'e>(
    db: impl sqlx::PgExecutor<'e>,
    series: Uuid,
    kind: &str,
    external: &str,
    lang: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO source_record AS s(provider,kind,external,language,generation,requested_by,state,deadline,entity_id,deferred)
         VALUES('tvdb',$1,$2,$3,$4,$5,'queued',now()+interval '15 minutes',$6,true)
         ON CONFLICT(provider,kind,external,language) DO UPDATE SET generation=excluded.generation,
             state='queued',deferred=true,attempts=0,continuation=NULL,error_code=NULL,
             lease_until=NULL,deadline=excluded.deadline
         WHERE (s.state='failed' AND s.deadline<now()-interval '1 hour')
             OR (s.state IN ('ready','missing') AND s.fresh_until<now())",
    )
    .bind(kind)
    .bind(external)
    .bind(lang)
    .bind(Uuid::new_v4())
    .bind(ENRICHMENT)
    .bind(series)
    .execute(db)
    .await?;
    Ok(())
}

/// Ask for the translated names of the series behind these TVDB episodes.
pub(super) async fn request(pool: &PgPool, ids: &[Uuid], language: &str) -> Result<()> {
    let Some(code) = code(language) else {
        return Ok(());
    };
    let series: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT DISTINCT s.entity_id,s.kind,s.external FROM claim c
         JOIN dependency d ON d.target=c.entity_id
         JOIN source_record s ON s.entity_id=d.source AND s.provider='tvdb'
           AND s.kind IN ('tv','anime') AND s.external !~ '/' AND s.document IS NOT NULL
         WHERE c.entity_id=ANY($1) AND c.kind IN ('episode','anime_episode') AND c.scheme='tvdb'
           AND NOT EXISTS (SELECT FROM source_record own WHERE own.entity_id=c.entity_id)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for (id, kind, external) in series {
        let page = format!("{external}{PART}{code}/0");
        queue(pool, id, &kind, &page, language).await?;
    }
    Ok(())
}

/// A full page means that the series has another one.
pub(super) async fn following(tx: &mut Tx<'_>, key: &SourceKey, facts: &Facts) -> Result<()> {
    let Some((series, code, page)) = address(&key.external) else {
        return Ok(());
    };
    if facts.links.len() < PAGE || page >= 20 {
        return Ok(());
    }
    let owner: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM source_record WHERE provider='tvdb' AND kind=$1 AND external=$2
           AND entity_id IS NOT NULL LIMIT 1",
    )
    .bind(&key.kind)
    .bind(series)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(owner) = owner {
        let next = format!("{series}{PART}{code}/{}", page + 1);
        queue(&mut **tx, owner, &key.kind, &next, &key.language).await?;
    }
    Ok(())
}

/// The saved pages of one series, by language.
pub(super) async fn pages(pool: &PgPool, series: Uuid) -> Result<Vec<(String, Facts)>> {
    type Page = (String, Option<Json<Facts>>, Option<Uuid>, Option<Vec<u8>>);
    let rows: Vec<Page> = sqlx::query_as(
        "SELECT language,CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END,archive_id,archive_sha
         FROM source_record WHERE entity_id=$1 AND provider='tvdb' AND external LIKE '%/episodes/%'
           AND document IS NOT NULL",
    )
    .bind(series)
    .fetch_all(pool)
    .await?;
    let mut pages = Vec::new();
    for (language, local, id, sha) in rows {
        if let Some(facts) = store::source_facts(local, id, sha).await? {
            pages.push((language, facts));
        }
    }
    Ok(pages)
}

/// Save the translations of an episode that has just been published.
pub(super) async fn publish(
    tx: &mut Tx<'_>,
    record: &Record,
    tvdb: &str,
    pages: &[(String, Facts)],
) -> Result<()> {
    for (language, facts) in pages {
        let link = facts.links.iter().find(|link| {
            !link.title.is_empty() && link.target.as_ref().is_some_and(|t| t.value == tvdb)
        });
        if let Some(link) = link {
            store::save(tx, variant(record.clone(), language, link), &[]).await?;
        }
    }
    Ok(())
}

/// Give each episode that only TVDB describes a variant in that language. The
/// original stays for other languages and for names without a translation.
pub(super) async fn apply(tx: &mut Tx<'_>, pages: &[(String, Facts)]) -> Result<()> {
    let mut wanted = BTreeMap::<(&str, &str), &Link>::new();
    for (language, facts) in pages {
        for link in &facts.links {
            if let Some(target) = &link.target
                && !link.title.is_empty()
            {
                wanted.insert((language, &target.value), link);
            }
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let values: Vec<&str> = wanted.keys().map(|k| k.1).collect();
    let owners: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT c.entity_id,c.value FROM claim c JOIN entity e ON e.id=c.entity_id
           AND NOT e.retired AND e.redirect IS NULL
         WHERE c.kind IN ('episode','anime_episode') AND c.scheme='tvdb' AND c.value=ANY($1)
           AND NOT EXISTS (SELECT FROM source_record own WHERE own.entity_id=c.entity_id)",
    )
    .bind(&values)
    .fetch_all(&mut **tx)
    .await?;
    let ids: Vec<Uuid> = owners.iter().map(|o| o.0).collect();
    let rows = if archive::catalog_enabled() {
        archive::catalog::documents(&archive::ClickHouse::connect()?, &ids).await?
    } else {
        sqlx::query_as::<_, archive::catalog::Row>(
            "SELECT entity_id,language,revision,body::text,links::text,localized::text,names
             FROM projection WHERE entity_id=ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await?
    };
    let owners: BTreeMap<Uuid, String> = owners.into_iter().collect();
    let languages: std::collections::BTreeSet<&str> = wanted.keys().map(|k| k.0).collect();
    for row in rows {
        if row.language != "und" {
            continue;
        }
        let Some(value) = owners.get(&row.entity_id) else {
            continue;
        };
        for language in &languages {
            if let Some(link) = wanted.get(&(*language, value.as_str())) {
                let record = serde_json::from_str::<Record>(&row.body)?;
                store::save(tx, variant(record, language, link), &[]).await?;
            }
        }
    }
    Ok(())
}

pub(super) fn variant(mut record: Record, language: &str, link: &Link) -> Record {
    record.language = language.to_owned();
    let original = std::mem::replace(&mut record.title, link.title.clone());
    if !record.aliases.contains(&original) {
        record.aliases.push(original);
    }
    if link.overview.is_some() {
        record.overview.clone_from(&link.overview);
    }
    record.evidence.insert(
        "title".into(),
        Evidence {
            source: "tvdb".into(),
            language: Some(language.to_owned()),
            rule: "translation".into(),
        },
    );
    record
}
