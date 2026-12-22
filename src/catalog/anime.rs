//! Translate numbering evidence without merging series and cour identities.
mod absolute;
pub mod order;
pub(super) mod recommendations;
pub mod seasons;
pub mod titles;
use super::{
    model::*,
    screen::{list, number, text},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgPool, types::Json};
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
        let role = match e.epno.category {
            1 => "regular",
            2 => "special",
            3 => "credits",
            4 => "trailer",
            5 => "parody",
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
        let Some(season) = number(&row["season"]["tvdb"]).filter(|s| *s >= 0) else {
            continue;
        };
        let offset = number(&row["episode_offset"]["tvdb"]).unwrap_or(0);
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
                scheme: "tvdb".into(),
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

pub fn partition(links: &mut [Link]) {
    let mut index = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    for l in links.iter().filter(|l| l.relation == "placement") {
        if let Some(tv) = l.placements.iter().find(|p| p.scheme == "tvdb") {
            for alt in l
                .placements
                .iter()
                .filter(|p| !matches!(p.scheme.as_str(), "tvdb" | "thexem"))
            {
                index
                    .entry((tv.season, tv.episode.clone()))
                    .or_default()
                    .insert(alt.clone());
            }
        }
    }
    for link in links
        .iter_mut()
        .filter(|l| matches!(l.relation.as_str(), "cour" | "placement"))
    {
        if let Some(tv) = link.placements.iter().find(|p| p.scheme == "tvdb")
            && let Some(alts) = index.get(&(tv.season, tv.episode.clone()))
        {
            link.placements.extend(alts.iter().cloned());
            link.placements.sort();
            link.placements.dedup();
        }
    }
}

pub(super) use absolute::publish as publish_absolute;

// Offline imports are privileged CLI operations. Only rows for the selected entity
// enter storage. Untrusted API users cannot inject mappings or arbitrary source URLs.
pub async fn import(pool: &PgPool, id: Uuid, source: &str, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= 16 * 1024 * 1024, "use a bounded extract");
    let mut tx = pool.begin().await?;
    super::lock(&mut tx).await?;
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM entity WHERE id=$1 AND NOT retired AND kind IN ('tv','anime')",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .context("expected an active series")?;
    ensure!(
        kind == "anime" || source == "orders",
        "only anime accepts AniDB and Anime Lists"
    );
    let ids: Claims = sqlx::query_as::<_, (String, String)>(
        "SELECT scheme,value FROM claim c JOIN entity e
        ON e.id=c.entity_id WHERE c.entity_id=$1 AND NOT e.retired",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    ensure!(!ids.is_empty(), "unknown series");
    let facts = match source {
        "orders" => super::orders::parse(&kind, &ids, bytes)?,
        "anime_lists" => mappings(
            ids.get("tvdb").context("need a TVDB series ID")?,
            &serde_json::from_slice(bytes)?,
        )?,
        "anidb" => anidb(bytes)?,
        _ => anyhow::bail!("expected anidb, anime_lists or orders"),
    };
    let external = facts.ids.get("anidb").map_or("extract", String::as_str);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM imported_source
        WHERE entity_id=$1 AND provider=$2 AND external<>$3",
    )
    .bind(id)
    .bind(source)
    .bind(external)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(count < 64, "too many entries for one series");
    if crate::archive::catalog_enabled() {
        crate::archive::evidence::import(&mut tx, id, source, external, &facts).await?;
    } else {
        sqlx::query(
            "INSERT INTO imported_source(entity_id,provider,external,facts) VALUES($1,$2,$3,$4)
             ON CONFLICT(entity_id,provider,external) DO UPDATE SET facts=excluded.facts,
             revision=imported_source.revision+1,imported_at=now() WHERE imported_source.facts<>excluded.facts",
        )
        .bind(id)
        .bind(source)
        .bind(external)
        .bind(Json(&facts))
        .execute(&mut *tx)
        .await?;
    }
    super::rebuild_locked(&mut tx, id).await?;
    if source == "anime_lists" {
        super::enrichment::mapped(&mut tx, id, &ids["tvdb"], &facts).await?;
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
            ["special", "credits", "trailer", "parody"]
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
}
