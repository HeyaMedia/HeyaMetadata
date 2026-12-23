//! A TVDB number is meaningful only in the aired order of its own series.
use super::{
    merge,
    model::*,
    screen::{image, list, number, text},
    store,
};
use anyhow::Result;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Resolve requested episode stubs from a previously fetched series. A
/// verified dependency and a TVDB claim are both required. Do not copy the
/// series blob into each episode or overwrite a separately published record.
pub(super) async fn materialize(pool: &PgPool, ids: &[Uuid]) -> Result<usize> {
    if ids.is_empty() || !crate::archive::catalog_enabled() {
        return Ok(0);
    }
    let unpublished: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM unnest($1::uuid[]) id
         WHERE NOT EXISTS (SELECT FROM projection WHERE entity_id=id)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let found = described(pool, &mut *pool.acquire().await?, &unpublished).await?;
    let mut pages = BTreeMap::new();
    let mut count = 0;
    for Described {
        record,
        links,
        root,
        external,
        generation,
        value,
    } in found
    {
        if let std::collections::btree_map::Entry::Vacant(entry) = pages.entry(root) {
            entry.insert(super::translations::pages(pool, root).await?);
        }
        let mut tx = pool.begin().await?;
        store::lock(&mut tx).await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM claim c JOIN dependency d ON d.target=c.entity_id
             JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
             JOIN entity p ON p.id=d.source AND NOT p.retired AND p.redirect IS NULL
             JOIN source_record s ON s.entity_id=p.id AND s.generation=$4 AND s.document IS NOT NULL
               AND s.provider='tvdb' AND s.external=$5
             WHERE c.entity_id=$1 AND c.scheme='tvdb' AND c.value=$2 AND p.id=$3
               AND NOT EXISTS (SELECT FROM projection WHERE entity_id=$1))",
        )
        .bind(record.id)
        .bind(&value)
        .bind(root)
        .bind(generation)
        .bind(&external)
        .fetch_one(&mut *tx)
        .await?;
        if valid {
            store::save(&mut tx, record.clone(), &links).await?;
            super::translations::publish(&mut tx, &record, &value, &pages[&root]).await?;
            count += 1;
        }
        tx.commit().await?;
    }
    Ok(count)
}

/// An episode that only the saved answer for its series describes.
pub(super) struct Described {
    pub record: Record,
    pub links: Vec<Link>,
    root: Uuid,
    external: String,
    generation: Uuid,
    /// The TVDB ID of the episode.
    value: String,
}

/// The episodes among `ids` as the TVDB answer for their series has them.
pub(super) async fn described(
    pool: &PgPool,
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<Described>> {
    let mut found = Vec::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let rows: Vec<(Uuid, String, String, Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT c.entity_id,c.kind,c.value,s.entity_id,s.external,s.generation
         FROM claim c JOIN entity child ON child.id=c.entity_id
         JOIN dependency d ON d.target=c.entity_id
         JOIN entity parent ON parent.id=d.source AND parent.redirect IS NULL AND NOT parent.retired
         JOIN source_record s ON s.entity_id=d.source AND s.provider='tvdb' AND s.document IS NOT NULL
            AND s.external !~ '/'
            AND s.kind=CASE c.kind WHEN 'anime_episode' THEN 'anime' ELSE 'tv' END
         WHERE c.entity_id=ANY($1) AND c.kind IN ('episode','anime_episode') AND c.scheme='tvdb'
           AND child.redirect IS NULL AND NOT child.retired
         ORDER BY s.entity_id,c.entity_id",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    for group in rows.chunk_by(|a, b| a.3 == b.3) {
        let (_, _, _, root, external, generation) = &group[0];
        let kind = if group[0].1 == "anime_episode" {
            "anime"
        } else {
            "tv"
        };
        let Some(raw) = crate::archive::answers::newest(pool, "tvdb", kind, external).await? else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let series = &payload["data"];
        if id(&series["id"]).as_ref() != Some(external) {
            continue;
        }
        let mut episodes = BTreeMap::new();
        for ep in list(&series["episodes"]) {
            if let Some(key) = id(&ep["id"])
                && id(&ep["seriesId"]).as_ref() == Some(external)
            {
                episodes
                    .entry(key)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(ep));
            }
        }
        for (target, kind, value, _, _, _) in group {
            if rows.iter().filter(|x| x.0 == *target).count() != 1 {
                continue;
            }
            let Some(Some(ep)) = episodes.get(value) else {
                continue;
            };
            let Some(facts) = episode(ep, kind == "anime_episode") else {
                continue;
            };
            let claims = facts.ids.clone();
            let input = merge::Input {
                provider: "tvdb".into(),
                language: "und".into(),
                external: value.clone(),
                facts,
            };
            let Some((record, links)) = merge::combine(*target, claims, "und", &[input]) else {
                continue;
            };
            found.push(Described {
                record,
                links,
                root: *root,
                external: external.clone(),
                generation: *generation,
                value: value.clone(),
            });
        }
    }
    Ok(found)
}

/// The seasons that TVDB's aired order adds to a series.
pub(super) struct Plan {
    tvdb: String,
    anime: bool,
    groups: BTreeMap<i32, BTreeMap<i32, Link>>,
    /// The new links to seasons. Name their targets before `seasons`.
    pub additions: Vec<Link>,
}

/// Fill gaps in the series hierarchy from TVDB aired positions. A published
/// TheXEM split is a complete alternate order and must stay intact.
pub(super) async fn fill_seasons(
    tx: &mut store::Tx<'_>,
    root: &mut Record,
    links: &mut Vec<Link>,
) -> Result<()> {
    let Some(mut plan) = plan(root, links) else {
        return Ok(());
    };
    super::relations::attach(tx, root.id, &mut plan.additions).await?;
    for (record, mut episodes) in seasons(root, links, plan) {
        let id = record.id;
        sqlx::query("DELETE FROM dependency WHERE source=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        super::relations::attach(tx, id, &mut episodes).await?;
        store::save(tx, record, &episodes).await?;
    }
    Ok(())
}

pub(super) fn plan(root: &Record, links: &[Link]) -> Option<Plan> {
    let (series, anime) = match &root.detail {
        Detail::Tv(s) => (s, false),
        Detail::Anime(s) => (s, true),
        _ => return None,
    };
    let Some(tvdb) = root.ids.get("tvdb").filter(|s| super::lookup::positive(s)) else {
        return None;
    };
    if !series.season_order.is_empty() {
        return None;
    }
    let existing: BTreeSet<_> = links
        .iter()
        .filter(|l| l.relation == "season")
        .filter_map(|l| l.position)
        .collect();
    let mut groups = BTreeMap::<i32, BTreeMap<i32, Link>>::new();
    let mut ambiguous = BTreeSet::new();
    let mut seen = BTreeMap::new();
    for link in links {
        if link.relation != "placement" || link.source.as_deref() != Some("tvdb") {
            continue;
        }
        let Some(target) = link.target.as_ref().filter(|target| {
            target.scheme == "tvdb"
                && super::lookup::positive(&target.value)
                && target.kind == if anime { "anime_episode" } else { "episode" }
        }) else {
            continue;
        };
        // TheXEM can add other numberings to the same link.
        let Some(pos) = link.placements.iter().find(|p| p.scheme == "tvdb") else {
            continue;
        };
        let Ok(n) = pos.episode.parse::<i32>() else {
            continue;
        };
        if n < 1 || pos.season < 0 {
            continue;
        }
        if let Some(old) = seen.insert(&target.value, pos.season) {
            ambiguous.extend([old, pos.season]);
        }
        if existing.contains(&pos.season) {
            continue;
        }
        let mut item = link.clone();
        item.relation = "episode".into();
        item.position = Some(n);
        if groups
            .entry(pos.season)
            .or_default()
            .insert(n, item)
            .is_some()
        {
            ambiguous.insert(pos.season);
        }
    }
    groups.retain(|number, _| !ambiguous.contains(number));
    if groups.is_empty() || groups.len() > 128 {
        return None;
    }
    let additions: Vec<Link> = groups
        .iter()
        .map(|(&number, eps)| Link {
            source: Some("tvdb".into()),
            relation: "season".into(),
            position: Some(number),
            title: if number == 0 {
                "Specials".into()
            } else {
                format!("Season {number}")
            },
            date: eps.values().find_map(|e| e.date.clone()),
            target: Some(Reference {
                kind: if anime { "anime_season" } else { "season" }.into(),
                scheme: "tvdb_order".into(),
                value: format!("{tvdb}/{number}"),
            }),
            ..Default::default()
        })
        .collect();
    Some(Plan {
        tvdb: tvdb.clone(),
        anime,
        groups,
        additions,
    })
}

/// Add the planned links to the series and make a record for each new season.
pub(super) fn seasons(
    root: &mut Record,
    links: &mut Vec<Link>,
    plan: Plan,
) -> Vec<(Record, Vec<Link>)> {
    let Plan {
        tvdb,
        anime,
        mut groups,
        additions,
    } = plan;
    let mut records = Vec::new();
    for link in additions {
        let (Some(id), Some(number)) = (link.entity_id, link.position) else {
            continue;
        };
        let Some(group) = groups.remove(&number) else {
            continue;
        };
        let episodes: Vec<_> = group.into_values().collect();
        let data = Season {
            series_id: tvdb.clone(),
            number,
            episode_count: Some(episodes.len() as i32),
            anidb_entry: None,
        };
        let record = Record {
            id,
            title: link.title.clone(),
            language: root.language.clone(),
            ids: Claims::from([("tvdb_order".into(), format!("{tvdb}/{number}"))]),
            aliases: vec![format!("{} {}", root.title, link.title)],
            artwork: Vec::new(),
            date: link.date.clone(),
            original_title: None,
            overview: None,
            genres: root.genres.clone(),
            lyrics: None,
            ratings: vec![],
            metrics: BTreeMap::new(),
            watch: None,
            detail: if anime {
                Detail::AnimeSeason(data)
            } else {
                Detail::Season(data)
            },
            evidence: [(
                "season_order".into(),
                Evidence {
                    source: "tvdb".into(),
                    language: None,
                    rule: "aired_order".into(),
                },
            )]
            .into(),
            counts: BTreeMap::new(),
            policy: root.policy,
        };
        records.push((record, episodes));
        links.push(link);
    }
    let count = links
        .iter()
        .filter(|l| l.relation == "season" && l.position.is_some_and(|n| n > 0))
        .count() as i32;
    if count > 0
        && let Detail::Tv(series) | Detail::Anime(series) = &mut root.detail
    {
        series.seasons = Some(series.seasons.unwrap_or_default().max(count));
    }
    records
}

fn id(v: &Value) -> Option<String> {
    v.as_u64().filter(|n| *n > 0).map(|n| n.to_string())
}

fn still(v: &Value) -> Option<String> {
    text(&v["image"]).filter(|s| s.starts_with("https://artworks.thetvdb.com/"))
}

fn locale(value: &str) -> Option<&str> {
    Some(match value {
        "eng" => "en-US",
        "jpn" => "ja-JP",
        "dan" => "da-DK",
        "fra" => "fr-FR",
        "deu" => "de-DE",
        "spa" => "es-ES",
        "ita" => "it-IT",
        "kor" => "ko-KR",
        "zho" => "zh-CN",
        "por" => "pt-PT",
        "nld" => "nl-NL",
        "swe" => "sv-SE",
        "nor" => "no-NO",
        "fin" => "fi-FI",
        "pol" => "pl-PL",
        "rus" => "ru-RU",
        short if short.len() == 2 && short.bytes().all(|c| c.is_ascii_lowercase()) => short,
        _ => return None,
    })
}

pub(super) fn episode(v: &Value, anime: bool) -> Option<Facts> {
    let season = number(&v["seasonNumber"]).filter(|n| *n >= 0)?;
    let episode = number(&v["number"]).filter(|n| *n > 0)?;
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), id(&v["id"])?);
    let detail = Episode {
        series_id: id(&v["seriesId"])?,
        season,
        episode,
        category: None,
        production_code: text(&v["productionCode"]),
        runtime: number(&v["runtime"]).filter(|n| *n > 0),
    };
    facts.detail = Some(if anime {
        Detail::AnimeEpisode(detail)
    } else {
        Detail::Episode(detail)
    });
    facts.date = text(&v["aired"]);
    facts.original_title = text(&v["name"]);
    if let Some(summary) = text(&v["overview"]) {
        facts.descriptions.insert("und".into(), summary);
    }
    for (field, key, values) in [
        ("nameTranslations", "name", &mut facts.titles),
        ("overviewTranslations", "overview", &mut facts.descriptions),
    ] {
        for row in list(&v["translations"][field]) {
            if let Some(lang) = row["language"].as_str().and_then(locale)
                && let Some(s) = text(&row[key])
            {
                values.entry(lang.to_owned()).or_insert(s);
            }
        }
    }
    facts.title = facts
        .titles
        .get("en-US")
        .cloned()
        .or_else(|| facts.original_title.clone())
        .or_else(|| Some(format!("Episode {episode}")));
    facts.aliases = facts
        .titles
        .values()
        .cloned()
        .chain(facts.original_title.clone())
        .collect();
    if let Some(url) = still(v) {
        facts.artwork.push(image("tvdb", "still", url, v));
    }
    for remote in list(&v["remoteIds"]) {
        if matches!(remote["sourceName"].as_str(), Some("IMDB" | "IMDb"))
            && let Some(value) = text(&remote["id"]).filter(|s| super::screen::valid_imdb(s, false))
        {
            facts.ids.insert("imdb".into(), value);
        }
    }
    Some(facts)
}

pub(super) fn placement(v: &Value, root: &str, season: i32, n: i32, anime: bool) -> Option<Link> {
    if season < 0 || n <= 0 || (!v["seriesId"].is_null() && id(&v["seriesId"])?.as_str() != root) {
        return None;
    }
    Some(Link {
        relation: "placement".into(),
        title: text(&v["name"]).unwrap_or_else(|| format!("Episode {n}")),
        target: Some(Reference {
            kind: if anime { "anime_episode" } else { "episode" }.into(),
            scheme: "tvdb".into(),
            value: id(&v["id"])?,
        }),
        date: text(&v["aired"]),
        image: still(v),
        duration_ms: number(&v["runtime"])
            .filter(|n| *n > 0)
            .map(|n| i64::from(n) * 60_000),
        placements: vec![Placement {
            scheme: "tvdb".into(),
            season,
            episode: n.to_string(),
            absolute: number(&v["absoluteNumber"])
                .filter(|n| *n > 0)
                .map(|n| n.to_string()),
        }],
        ..Default::default()
    })
}

pub(super) fn season(v: &Value, anime: bool) -> Option<Facts> {
    if v["type"]["type"] != "official" {
        return None;
    }
    let root = id(&v["seriesId"])?;
    let s = number(&v["number"]).filter(|n| *n >= 0)?;
    let mut facts = Facts::default();
    facts.ids.insert("tvdb".into(), id(&v["id"])?);
    facts.title = Some(format!("Season {s}"));
    let mut slots = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for ep in list(&v["episodes"]) {
        if number(&ep["seasonNumber"]) != Some(s) || id(&ep["seriesId"]).as_deref() != Some(&root) {
            continue;
        }
        let n = number(&ep["number"])?;
        let mut link = placement(ep, &root, s, n, anime)?;
        link.position = Some(n);
        link.relation = "episode".into();
        link.overview = text(&ep["overview"]);
        if !ids.insert(id(&ep["id"])?) || slots.insert(n, link).is_some() {
            return None;
        }
    }
    facts.links = slots.into_values().collect();
    let data = Season {
        series_id: root,
        number: s,
        episode_count: Some(facts.links.len().try_into().ok()?),
        anidb_entry: None,
    };
    facts.detail = Some(if anime {
        Detail::AnimeSeason(data)
    } else {
        Detail::Season(data)
    });
    Some(facts)
}
