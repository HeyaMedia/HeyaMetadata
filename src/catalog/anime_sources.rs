//! Scope provider detail to a mapped entry. A series can cover several cours.
//! Only a reviewed Anime Lists mapping can supply the upstream entry ID.
use super::{
    anime,
    lookup::positive,
    model::*,
    screen::{image, text},
};
use crate::movies::SourceKey;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) async fn saved<'a>(
    db: impl sqlx::PgExecutor<'a>,
    id: Uuid,
) -> Result<Option<(String, Facts)>> {
    let mapping = sqlx::query_as(
        "SELECT c.value, CASE WHEN m.archive_id IS NULL THEN m.facts END, m.archive_id,m.archive_sha
         FROM claim c CROSS JOIN LATERAL (
            SELECT facts,archive_id,archive_sha FROM imported_source
              WHERE entity_id=c.entity_id AND provider='anime_lists'
            UNION ALL
            SELECT coalesce(facts,document),archive_id,archive_sha FROM source_record
              WHERE entity_id=c.entity_id AND provider='anime_lists' AND external=c.value AND document IS NOT NULL
            LIMIT 1
         ) m WHERE c.entity_id=$1 AND c.kind='anime' AND c.scheme='tvdb'",
    ).bind(id).fetch_optional(db).await?;
    let Some((tvdb, local, key, sha)) = mapping else {
        return Ok(None);
    };
    Ok(super::store::source_facts(local, key, sha)
        .await?
        .map(|facts| (tvdb, facts)))
}

pub async fn key<'a>(
    db: impl sqlx::PgExecutor<'a>,
    id: Uuid,
    ids: &Claims,
    section: &str,
) -> Result<Option<SourceKey>> {
    let Some((tvdb, facts)) = saved(db, id).await? else {
        return Ok(None);
    };
    if ids.get("tvdb") != Some(&tvdb) {
        return Ok(None);
    }
    Ok(scoped(&facts, &tvdb, section))
}

pub(super) fn scoped(facts: &Facts, tvdb: &str, section: &str) -> Option<SourceKey> {
    let (scheme, external) = section.split_once(':')?;
    if !matches!(scheme, "anidb" | "kitsu" | "mal" | "anilist")
        || !positive(external)
        || !positive(tvdb)
    {
        return None;
    }
    let mut matched = facts
        .links
        .iter()
        .filter(|l| {
            l.relation == "cour" && l.external_ids.get(scheme).is_some_and(|s| s == external)
        })
        .filter_map(|l| l.external_ids.get("anidb").filter(|s| positive(s)));
    let aid = matched.next()?;
    if matched.any(|other| other != aid) {
        return None;
    }
    Some(SourceKey::new(
        scheme,
        "anime",
        &format!("{tvdb}/{aid}/{external}"),
        "und",
    ))
}

pub fn address(key: &SourceKey) -> Option<(&str, &str, &str)> {
    let mut parts = key.external.split('/');
    let (tvdb, aid, external) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || ![tvdb, aid, external].into_iter().all(positive) {
        return None;
    }
    Some((tvdb, aid, external))
}
pub fn parse(key: &SourceKey, body: &[u8]) -> Option<Facts> {
    let (tvdb, aid, external) = address(key)?;
    if key.provider == "anidb" {
        let f = anime::anidb(body).ok()?;
        if aid != external || f.ids.get("anidb")?.as_str() != aid {
            return None;
        }
        let mut f = anime::scoped_entry(aid, f);
        f.ids.insert("tvdb".into(), tvdb.into());
        return Some(f);
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let mut titles = Claims::new();
    let (title, category, poster, date) = match key.provider.as_str() {
        "kitsu" => {
            let row = &v["data"];
            if row["type"] != "anime" || row["id"] != external {
                return None;
            }
            let attr = &row["attributes"];
            for (lang, name) in attr["titles"].as_object().into_iter().flatten() {
                if let Some(name) = text(name) {
                    titles.insert(lang.replace('_', "-"), name);
                }
            }
            (
                text(&attr["canonicalTitle"])?,
                text(&attr["subtype"]),
                text(&attr["posterImage"]["original"])
                    .or_else(|| text(&attr["posterImage"]["large"])),
                text(&attr["startDate"]),
            )
        }
        "mal" => {
            if v["id"].as_i64()?.to_string() != external {
                return None;
            }
            for lang in ["ja", "en"] {
                if let Some(s) = text(&v["alternative_titles"][lang]) {
                    titles.insert(lang.into(), s);
                }
            }
            (
                text(&v["title"])?,
                text(&v["media_type"]),
                text(&v["main_picture"]["large"]),
                text(&v["start_date"]),
            )
        }
        "anilist" => {
            let row = &v["data"]["Media"];
            if row["id"].as_i64()?.to_string() != external || row["type"] != "ANIME" {
                return None;
            }
            for (lang, col) in [("ja", "native"), ("ja-Latn", "romaji"), ("en", "english")] {
                if let Some(s) = text(&row["title"][col]) {
                    titles.insert(lang.into(), s);
                }
            }
            (
                text(&row["title"]["english"]).or_else(|| text(&row["title"]["romaji"]))?,
                text(&row["format"]),
                text(&row["coverImage"]["extraLarge"])
                    .or_else(|| text(&row["coverImage"]["large"])),
                None,
            )
        }
        _ => return None,
    };
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), tvdb.into());
    let art = poster.filter(|s| s.starts_with("https://"));
    let mut entry = Link {
        relation: "entry_title".into(),
        title,
        titles,
        role: category,
        date,
        target: Some(Reference {
            kind: "anime_entry".into(),
            scheme: "anidb".into(),
            value: aid.into(),
        }),
        external_ids: Claims::from([(key.provider.clone(), external.into())]),
        image: art.clone(),
        ..Default::default()
    };
    if let Some(path) = art {
        let sizes = match key.provider.as_str() {
            "kitsu" => &v["data"]["attributes"]["posterImage"],
            "anilist" => &v["data"]["Media"]["coverImage"],
            _ => &v["main_picture"],
        };
        let poster = image(&key.provider, "entry_poster", path, sizes);
        entry.image_thumbnail = poster.thumbnail.clone();
        facts.artwork.push(poster);
    }
    facts.links.push(entry);
    let suggestions = match key.provider.as_str() {
        "anilist" => v["data"]["Media"]["recommendations"]["nodes"].as_array(),
        "mal" => v["recommendations"].as_array(),
        _ => None,
    };
    for (index, item) in suggestions.into_iter().flatten().take(25).enumerate() {
        let (row, score) = if key.provider == "anilist" {
            (&item["mediaRecommendation"], item["rating"].as_f64())
        } else {
            (&item["node"], item["num_recommendations"].as_f64())
        };
        let Some(id) = row["id"]
            .as_u64()
            .filter(|n| *n > 0)
            .map(|id| id.to_string())
        else {
            continue;
        };
        if id == external || (key.provider == "anilist" && row["type"] != "ANIME") {
            continue;
        }
        let Some(title) = text(&row["title"]["english"])
            .or_else(|| text(&row["title"]["romaji"]))
            .or_else(|| text(&row["title"]))
        else {
            continue;
        };
        facts.links.push(Link {
            relation: "recommendation".into(),
            title,
            image: text(&row["coverImage"]["large"])
                .or_else(|| text(&row["main_picture"]["large"])),
            target: Some(Reference {
                kind: "anime".into(),
                scheme: key.provider.clone(),
                value: id,
            }),
            position: Some(index as i32 + 1),
            score,
            ..Default::default()
        });
    }
    Some(facts)
}

const LISTS_URL: &str =
    "https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-mini.json";

async fn download(url: &str) -> Result<Vec<u8>> {
    let mut res = reqwest::Client::builder()
        .no_proxy()
        .user_agent("HeyaMetadata/0.1 (Anime Lists import)")
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 12 * 1024 * 1024,
            "mapping file too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

// One lazy download per worker per day. Keep only TVDB-indexed extracts
// in memory. A failed download also cools down across unrelated titles.
#[derive(Default)]
pub(crate) struct Lists {
    cached: tokio::sync::Mutex<Option<Snapshot>>,
}
struct Snapshot {
    until: std::time::Instant,
    by_tvdb: Option<std::collections::BTreeMap<u64, Vec<Value>>>,
}
impl Lists {
    pub(crate) async fn lookup(
        &self,
        tvdb: &str,
        fixture: Option<&str>,
    ) -> Result<Option<(Facts, Vec<u8>)>> {
        let number = tvdb.parse::<u64>()?;
        let mut cache = self.cached.lock().await;
        let now = std::time::Instant::now();
        if cache.as_ref().is_none_or(|s| s.until <= now) {
            *cache = Some(Snapshot {
                until: now + std::time::Duration::from_secs(300),
                by_tvdb: None,
            });
            let url = fixture.map(|origin| format!("{origin}/anime-list-mini.json"));
            let bytes = download(url.as_deref().unwrap_or(LISTS_URL)).await?;
            let rows: Vec<Value> = serde_json::from_slice(&bytes)?;
            let mut by_tvdb = std::collections::BTreeMap::<_, Vec<_>>::new();
            for row in rows {
                if let Some(id) = row["tvdb_id"].as_u64().filter(|n| *n > 0) {
                    by_tvdb.entry(id).or_default().push(row);
                }
            }
            ensure!(!by_tvdb.is_empty(), "empty Anime Lists snapshot");
            *cache = Some(Snapshot {
                until: now + std::time::Duration::from_secs(86400),
                by_tvdb: Some(by_tvdb),
            });
        }
        let index = cache
            .as_ref()
            .and_then(|s| s.by_tvdb.as_ref())
            .context("Anime Lists cooling down")?;
        let Some(rows) = index.get(&number) else {
            return Ok(None);
        };
        let rows = Value::Array(rows.clone());
        let Ok(mut facts) = anime::mappings(tvdb, &rows) else {
            return Ok(None);
        };
        facts.ids.insert("tvdb".into(), tvdb.into());
        Ok(Some((facts, serde_json::to_vec(&rows)?)))
    }
}

// One operator download serves all selected series.
pub async fn fetch_lists(
    pool: &PgPool,
    ids: &[Uuid],
    file: Option<&std::path::Path>,
) -> Result<()> {
    ensure!((1..=64).contains(&ids.len()), "select 1 to 64 series");
    let mut selected = Vec::new();
    for &id in ids {
        let tvdb: String = sqlx::query_scalar(
            "SELECT value FROM claim c JOIN entity e ON c.entity_id=e.id
            WHERE c.entity_id=$1 AND c.kind='anime' AND scheme='tvdb' AND NOT e.retired",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?
        .context("expected anime with a TVDB ID")?;
        selected.push((id, tvdb));
    }
    let bytes = if let Some(path) = file {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        tokio::fs::File::open(path)
            .await?
            .take(12 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= 12 * 1024 * 1024, "mapping file too large");
        bytes
    } else {
        download(LISTS_URL).await?
    };
    let rows: Vec<Value> = serde_json::from_slice(&bytes)?;
    anime::recommendations::index(pool, &rows).await?;
    for (id, tvdb) in selected {
        let number = tvdb.parse::<u64>()?;
        let filtered: Vec<_> = rows
            .iter()
            .filter(|v| v["tvdb_id"].as_u64() == Some(number))
            .collect();
        if filtered.is_empty() {
            println!("{id} · no mapping");
            continue;
        }
        anime::import(pool, id, "anime_lists", &serde_json::to_vec(&filtered)?).await?;
        println!("{id} · {} candidate rows", filtered.len());
    }
    Ok(())
}
