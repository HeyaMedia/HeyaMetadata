//! Translate numbering evidence without merging series and cour identities.
pub(super) mod absolute;
pub(crate) mod collections;
pub(crate) mod maps;
mod merged;
pub(super) mod order;
pub(super) mod seasons;
pub(super) mod spread;
pub mod titles;
use super::{
    model::*,
    screen::{list, number, text},
};
use crate::sources;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

fn decimal(v: &Value) -> Option<String> {
    if v.as_f64()? <= 0.0 {
        return None;
    }
    Some(v.to_string().trim_end_matches(".0").to_owned())
}

pub fn xem(id: &str, v: &Value) -> Option<Facts> {
    if v["result"] != "success" {
        return None;
    }
    let mut f = Facts::default();
    f.ids.insert("tvdb".into(), id.to_owned());
    for row in list(&v["data"]) {
        let mut placements = Vec::new();
        for scheme in ["tvdb", "anidb", "scene", "dvd", "absolute"] {
            let address = &row[scheme];
            if let Some(season) = number(&address["season"]).filter(|n| *n >= 0)
                && let Some(episode) = decimal(&address["episode"])
            {
                placements.push(Placement {
                    scheme: scheme.into(),
                    season,
                    episode,
                    absolute: decimal(&address["absolute"]),
                });
            }
        }
        let Some(tvdb) = placements.iter().find(|p| p.scheme == "tvdb") else {
            continue;
        };
        let title = format!("TVDB S{} E{}", tvdb.season, tvdb.episode);
        f.links.push(Link {
            relation: "placement".into(),
            title,
            placements,
            ..Default::default()
        });
    }
    f.links.sort_by(|a, b| a.placements.cmp(&b.placements));
    f.links.dedup();
    (!f.links.is_empty()).then_some(f)
}

#[derive(Deserialize)]
struct Anime {
    #[serde(rename = "@id")]
    aid: u64,
    titles: Titles,
    #[serde(default)]
    episodes: Episodes,
    #[serde(default)]
    relatedanime: Related,
    startdate: Option<String>,
    enddate: Option<String>,
    description: Option<String>,
    #[serde(rename = "type")]
    category: Option<String>,
}
#[derive(Default, Deserialize)]
struct Related {
    #[serde(default)]
    anime: Vec<RelatedAnime>,
}
#[derive(Deserialize)]
struct RelatedAnime {
    #[serde(rename = "@id")]
    aid: u64,
    #[serde(rename = "@type")]
    relation: String,
    #[serde(rename = "$text", default)]
    title: String,
}
#[derive(Deserialize)]
struct Titles {
    title: Vec<Title>,
}
#[derive(Deserialize)]
struct Title {
    #[serde(rename = "@type", default)]
    role: String,
    #[serde(rename = "@lang", alias = "@xml:lang", default)]
    lang: String,
    #[serde(rename = "$text")]
    value: String,
}
#[derive(Default, Deserialize)]
struct Episodes {
    #[serde(default)]
    episode: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "@id")]
    id: u64,
    epno: Number,
    airdate: Option<String>,
    #[serde(default)]
    title: Vec<Title>,
}
#[derive(Deserialize)]
struct Number {
    #[serde(rename = "@type")]
    category: u8,
    #[serde(rename = "$text")]
    value: String,
}

pub fn anidb(xml: &[u8]) -> Result<Facts> {
    let anime: Anime = quick_xml::de::from_reader(xml)?;
    ensure!(anime.aid > 0, "invalid AniDB identity");
    let mut f = Facts::default();
    f.ids.insert("anidb".into(), anime.aid.to_string());
    f.title = Some(
        anime
            .titles
            .title
            .iter()
            .find(|t| t.role == "main")
            .or_else(|| anime.titles.title.first())
            .context("missing anime title")?
            .value
            .clone(),
    );
    for title in anime.titles.title {
        if title.role == "official" {
            f.titles.insert(title.lang.clone(), title.value.clone());
        }
        if title.lang == "ja" && title.role == "official" {
            f.original_title = Some(title.value.clone());
        }
        f.aliases.push(title.value);
    }
    f.date = anime.startdate;
    if let Some(summary) = anime.description {
        f.descriptions.insert("en".into(), summary);
    }
    f.detail = Some(Detail::Anime(Series {
        format: anime.category,
        last_air_date: anime.enddate,
        ..Default::default()
    }));
    for edge in anime.relatedanime.anime {
        if edge.aid == anime.aid || edge.aid == 0 {
            continue;
        }
        f.links.push(Link {
            relation: "related_anime".into(),
            title: edge.title,
            role: Some(edge.relation),
            target: Some(entry_ref(&edge.aid.to_string())),
            ..Default::default()
        });
    }
    for e in anime.episodes.episode {
        // Openings, endings, trailers and parodies are no episodes.
        let role = match e.epno.category {
            1 => "regular",
            2 => "special",
            3..=5 => continue,
            _ => "other",
        };
        let title = e
            .title
            .iter()
            .find(|t| t.lang == "en")
            .or_else(|| e.title.first())
            .map_or_else(|| e.epno.value.clone(), |t| t.value.clone());
        let regular = e.epno.category == 1;
        f.links.push(Link {
            relation: "episode".into(),
            title,
            role: Some(role.into()),
            date: e.airdate,
            target: Some(Reference {
                kind: "anime_episode".into(),
                scheme: "anidb".into(),
                value: e.id.to_string(),
            }),
            placements: vec![Placement {
                scheme: "anidb".into(),
                season: i32::from(regular),
                absolute: regular.then(|| e.epno.value.clone()),
                episode: e.epno.value,
            }],
            ..Default::default()
        });
    }
    Ok(f)
}

fn entry_ref(id: &str) -> Reference {
    Reference {
        kind: "anime_entry".into(),
        scheme: "anidb".into(),
        value: id.into(),
    }
}

// A cour, movie or OVA owns its title, date and format. Keep those claims
// on the entry instead of competing with the parent show's localized fields.
pub fn scoped_entry(id: &str, mut facts: Facts) -> Facts {
    let mut scoped = Facts::default();
    let role = match facts.detail.take() {
        Some(Detail::Anime(series)) => series.format,
        _ => None,
    };
    scoped.links.push(Link {
        title: facts.title.unwrap_or_else(|| format!("AniDB {id}")),
        relation: "franchise".into(),
        titles: facts.titles,
        role,
        target: Some(entry_ref(id)),
        date: facts.date,
        external_ids: facts.ids,
        ..Default::default()
    });
    for mut item in facts.links {
        item.external_ids
            .insert("anidb_parent".into(), id.to_owned());
        scoped.links.push(item);
    }
    scoped
}

pub fn mappings(tvdb: &str, v: &Value) -> Result<Facts> {
    mappings_from_rows(tvdb, list(v))
}

pub(super) fn mappings_from_rows(tvdb: &str, rows: &[Value]) -> Result<Facts> {
    let mut f = Facts::default();
    for row in rows {
        if row["tvdb_id"].as_u64().map(|n| n.to_string()).as_deref() != Some(tvdb) {
            continue;
        }
        let Some(aid) = row["anidb_id"].as_u64().filter(|n| *n > 0) else {
            continue;
        };
        let of = |scheme: &str| {
            let offset = number(&row["episode_offset"][scheme]).unwrap_or(0);
            (number(&row["season"][scheme]), offset)
        };
        // An entry that runs on through TVDB's seasons has none of them. It has a
        // season at TMDB, or counts from the first episode of the series.
        let (scheme, season, offset) = match (of("tvdb"), of("tmdb")) {
            ((Some(season), offset), _) => ("tvdb", season, offset),
            ((None, _), (Some(season), offset)) => ("tmdb", season, offset),
            ((None, offset), (None, _)) => ("absolute", 0, offset),
        };
        if season < 0 {
            continue;
        }
        let mut ids = Claims::new();
        for key in ["anidb", "mal", "anilist", "kitsu"] {
            if let Some(id) = row[format!("{key}_id")].as_u64().filter(|i| *i > 0) {
                ids.insert(key.to_owned(), id.to_string());
            }
        }
        f.links.push(Link {
            relation: "cour".into(),
            role: text(&row["type"]),
            title: text(&row["title"]).unwrap_or_else(|| format!("AniDB {aid}")),
            target: Some(Reference {
                kind: "anime_entry".into(),
                scheme: "anidb".into(),
                value: aid.to_string(),
            }),
            external_ids: ids,
            placements: vec![Placement {
                scheme: scheme.into(),
                season,
                episode: (i64::from(offset) + 1).to_string(),
                absolute: None,
            }],
            ..Default::default()
        });
    }
    f.links.sort_by(|a, b| a.target.cmp(&b.target));
    f.links.dedup();
    ensure!(!f.links.is_empty(), "no mapping for this TVDB series");
    Ok(f)
}

// Offline imports are privileged CLI operations. Only rows for the selected entity
// enter storage. Untrusted API users cannot inject mappings or arbitrary source URLs.
pub async fn import(pool: &PgPool, id: Uuid, source: &str, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= 16 * 1024 * 1024, "use a bounded extract");
    let mut tx = pool.begin().await?;
    let show: Option<(i32, bool)> = sqlx::query_as(
        "SELECT s.item_id,s.anime FROM items i JOIN shows s ON s.item_id=i.id WHERE i.uuid=$1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let (show, anime) = show.context("expected a series")?;
    ensure!(
        anime || source == "orders",
        "only anime accepts AniDB and Anime Lists"
    );
    let ids: Claims = sqlx::query_as::<_, (String, String)>(
        "SELECT provider,value FROM external_ids WHERE item_id=$1",
    )
    .bind(show)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    ensure!(!ids.is_empty(), "unknown series");
    let kind = if anime { "anime" } else { "tv" };
    let (facts, key) = match source {
        "orders" => (super::orders::parse(kind, &ids, bytes)?, "extract".into()),
        "anime_lists" => {
            let tvdb = ids.get("tvdb").context("need a TVDB series ID")?;
            (
                mappings(tvdb, &serde_json::from_slice(bytes)?)?,
                tvdb.clone(),
            )
        }
        "anidb" => {
            let entry = anidb(bytes)?;
            let aid = entry.ids["anidb"].clone();
            (scoped_entry(&aid, entry), aid)
        }
        _ => anyhow::bail!("expected anidb, anime_lists or orders"),
    };
    let entry = sources::request(&mut tx, Some(show), source, "import", &key, "und").await?;
    let new = sources::answer(&mut tx, entry, bytes).await?;
    sources::finish(&mut tx, entry, sources::Finish::Ready).await?;
    if new {
        super::save::save(&mut tx, entry, show, source, "und", &facts).await?;
    }
    if source == "anime_lists" {
        super::enrichment::plan(&mut tx, show).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn types_and_unicode_survive_same_day() {
        let f=anidb(r#"<anime id="7"><titles><title type="main" xml:lang="x-jat">86</title><title type="official" xml:lang="ja">８６</title></titles><episodes>
          <episode id="1"><epno type="2">S1</epno><airdate>2021-01-01</airdate></episode>
          <episode id="2"><epno type="3">C1</epno><airdate>2021-01-01</airdate></episode>
          <episode id="3"><epno type="4">T1</epno></episode>
          <episode id="4"><epno type="5">P1</epno></episode></episodes></anime>"#.as_bytes()).unwrap();
        assert_eq!(f.original_title.as_deref(), Some("８６"));
        assert_eq!(
            f.links
                .iter()
                .filter_map(|l| l.role.as_deref())
                .collect::<Vec<_>>(),
            ["special"]
        );
        assert!(f.links.iter().all(|l| l.placements[0].absolute.is_none()));
    }
}

#[cfg(test)]
mod mapping_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn competing_offsets_and_cour_ids_remain_scoped() {
        let cases = json!([
            {"anidb_id":411,"tvdb_id":86,"season":{"tvdb":1},"episode_offset":{"tvdb":11},"mal_id":15},
            {"anidb_id":412,"tvdb_id":86,"season":{"tvdb":1},"episode_offset":{"tvdb":11},"mal_id":16}
        ]);
        let f = mappings("86", &cases).unwrap();
        assert_eq!(f.links.len(), 2);
        assert_eq!(f.links[0].placements, f.links[1].placements);
        assert_ne!(f.links[0].external_ids, f.links[1].external_ids);
        assert!(f.ids.is_empty());
    }

    #[test]
    fn an_entry_that_runs_through_every_season_is_kept() {
        let cases = json!([
            {"anidb_id":421,"tvdb_id":87,"type":"TV"},
            {"anidb_id":422,"tvdb_id":87,"type":"TV","season":null,"episode_offset":{"tvdb":175}},
            {"anidb_id":423,"tvdb_id":87,"type":"TV","season":{"tmdb":1}},
            {"anidb_id":424,"tvdb_id":87,"type":"TV","season":{"tvdb":3,"tmdb":2}},
            {"anidb_id":425,"tvdb_id":87,"type":"TV","season":{"tvdb":-1}}
        ]);
        let f = mappings("87", &cases).unwrap();
        let places = f.links.iter().map(|l| &l.placements[0]);
        let places: Vec<_> = places
            .map(|p| (p.scheme.as_str(), p.season, p.episode.as_str()))
            .collect();
        assert_eq!(
            places,
            [
                ("absolute", 0, "1"),
                ("absolute", 0, "176"),
                ("tmdb", 1, "1"),
                ("tvdb", 3, "1")
            ]
        );
    }
}
