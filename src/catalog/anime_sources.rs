//! Scope provider detail to a mapped entry. A series can cover several cours.
//! Only a reviewed Anime Lists mapping can supply the upstream entry ID.
use super::{
    anime,
    lookup::positive,
    model::*,
    screen::{image, text},
};
use crate::{movies::SourceKey, response_body, sources};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::collections::BTreeMap;
use uuid::Uuid;

/// What Anime Lists says about a show, with its TVDB ID.
pub(super) async fn saved(conn: &mut PgConnection, show: i32) -> Result<Option<(String, Facts)>> {
    let source: Option<(i32, String)> = sqlx::query_as(concat!(
        "SELECT id,key FROM sources WHERE item_id=$1 AND provider='anime_lists' AND ",
        crate::sources::has_answer!("sources"),
        " ORDER BY section='import',id LIMIT 1"
    ))
    .bind(show)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((source, tvdb)) = source else {
        return Ok(None);
    };
    let Some(body) = sources::body(conn, source).await? else {
        return Ok(None);
    };
    let rows: Vec<Value> = serde_json::from_slice(&body)?;
    Ok(anime::mappings_from_rows(&tvdb, &rows)
        .ok()
        .map(|facts| (tvdb, facts)))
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

/// What the kept answers for the other entries of the show relate it to, with
/// their names and episodes. A save replaces what its provider said, and an answer for one entry
/// says nothing against those of another. None for any other answer.
pub(super) async fn siblings(
    conn: &mut PgConnection,
    source: i32,
    show: i32,
) -> Result<Option<Vec<Link>>> {
    let own: Option<(String, String)> = sqlx::query_as(
        "SELECT provider,key FROM sources
         WHERE id=$1 AND section='anime' AND provider IN ('anidb','anilist','kitsu','mal')",
    )
    .bind(source)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((provider, key)) = own else {
        return Ok(None);
    };
    if address(&SourceKey::new(&provider, "anime", &key, "und")).is_none() {
        return Ok(None);
    }
    // One entry of a show at a time, so that each reads what the other kept.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('anime entries '||$1,0))")
        .bind(show.to_string())
        .execute(&mut *conn)
        .await?;
    let kept: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.key,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         WHERE s.item_id=$1 AND s.provider=$2 AND s.section='anime' AND s.id<>$3 ORDER BY s.id",
    )
    .bind(show)
    .bind(&provider)
    .bind(source)
    .fetch_all(conn)
    .await?;
    let mut links = Vec::new();
    for (key, body) in kept {
        let key = SourceKey::new(&provider, "anime", &key, "und");
        let facts = parse(&key, &sources::unpack(&body)?);
        links.extend(facts.into_iter().flat_map(|f| f.links).filter(|l| {
            matches!(
                l.relation.as_str(),
                "recommendation" | "related_anime" | "franchise" | "entry_title" | "episode"
            )
        }));
    }
    Ok(Some(links))
}

pub(crate) const LISTS_URL: &str =
    "https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-mini.json";
const LISTS_MAX_BYTES: usize = 12 * 1024 * 1024;

pub(crate) async fn download(url: &str) -> Result<Vec<u8>> {
    let response = crate::loopback::guard(reqwest::Client::builder().no_proxy())
        .user_agent("HeyaMetadata/0.1 (Anime Lists import)")
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    response_body::read(response, LISTS_MAX_BYTES)
        .await
        .map_err(|error| match error {
            response_body::Error::TooLarge => anyhow::anyhow!("mapping file too large"),
            response_body::Error::Read(error) => error.into(),
        })
}

type ListsIndex = BTreeMap<u64, Vec<Value>>;

fn index_lists(rows: Vec<Value>) -> ListsIndex {
    let mut by_tvdb = ListsIndex::new();
    for row in rows {
        if let Some(id) = row["tvdb_id"].as_u64() {
            by_tvdb.entry(id).or_default().push(row);
        }
    }
    by_tvdb
}

// One lazy download per worker per day. Keep only TVDB-indexed extracts
// in memory. A failed download also cools down across unrelated titles.
#[derive(Default)]
pub(crate) struct Lists {
    cached: tokio::sync::Mutex<Option<Snapshot>>,
}
struct Snapshot {
    until: std::time::Instant,
    by_tvdb: Option<ListsIndex>,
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
            let mut by_tvdb = index_lists(serde_json::from_slice(&bytes)?);
            by_tvdb.remove(&0);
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
        let Ok(mut facts) = anime::mappings_from_rows(tvdb, rows) else {
            return Ok(None);
        };
        facts.ids.insert("tvdb".into(), tvdb.into());
        Ok(Some((facts, serde_json::to_vec(rows)?)))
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
            "SELECT x.value FROM items i JOIN shows s ON s.item_id=i.id AND s.anime
             JOIN external_ids x ON x.item_id=i.id AND x.kind='show' AND x.provider='tvdb'
             WHERE i.uuid=$1",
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
            .take((LISTS_MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= LISTS_MAX_BYTES, "mapping file too large");
        bytes
    } else {
        download(LISTS_URL).await?
    };
    let by_tvdb = index_lists(serde_json::from_slice(&bytes)?);
    for (id, tvdb) in selected {
        let number = tvdb.parse::<u64>()?;
        let Some(rows) = by_tvdb.get(&number) else {
            println!("{id} · no mapping");
            continue;
        };
        anime::import(pool, id, "anime_lists", &serde_json::to_vec(rows)?).await?;
        println!("{id} · {} candidate rows", rows.len());
    }
    Ok(())
}
