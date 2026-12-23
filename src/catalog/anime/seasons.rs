//! Materialize mapped seasons inside the same transaction as the series.
//! The parent keeps the original provider season. Its episode targets are reused.
use crate::catalog::{Tx, change, model::*, relations, store};
use anyhow::Result;
use sqlx::types::Json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

// Reuse a temporarily withdrawn mapping, respecting manual retirements.
pub async fn activate(tx: &mut Tx<'_>, links: &[Link]) -> Result<()> {
    let refs: Vec<_> = links
        .iter()
        .filter_map(|l| l.target.as_ref())
        .filter(|t| t.scheme == "thexem_order")
        .map(|t| t.value.as_str())
        .collect();
    if refs.is_empty() {
        return Ok(());
    }
    let restored: Vec<Uuid>=sqlx::query_scalar("UPDATE entity e SET retired=false FROM claim c
        WHERE c.kind='anime_season' AND c.scheme='thexem_order' AND c.value=ANY($1)
        AND c.entity_id=e.id AND e.retired AND e.redirect IS NULL
        AND NOT EXISTS (SELECT FROM identity_decision WHERE original=e.id AND action='retire') RETURNING e.id")
        .bind(refs).fetch_all(&mut **tx).await?;
    for id in restored {
        visibility(tx, id, "upsert").await?;
    }
    Ok(())
}

async fn visibility(tx: &mut Tx<'_>, id: Uuid, action: &str) -> Result<()> {
    if crate::archive::catalog_enabled() && action == "upsert" {
        // A tombstone hides the previous document. Have write() publish a
        // replacement even if the resulting season has the same contents.
        sqlx::query("UPDATE projection SET catalog_digest=NULL WHERE entity_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        return Ok(());
    }
    let versions: Vec<(String, i64)> = sqlx::query_as(
        "UPDATE projection SET revision=revision+1 WHERE entity_id=$1 RETURNING language,revision",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    for (lang, rev) in versions {
        change(tx, id, &lang, rev, action, None).await?;
    }
    Ok(())
}

pub async fn withdraw(tx: &mut Tx<'_>, root: &str, keep: &BTreeSet<Uuid>) -> Result<()> {
    let old: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE entity e SET retired=true FROM claim c
        WHERE c.kind='anime_season' AND c.scheme='thexem_order' AND split_part(c.value,'/',1)=$1
        AND c.entity_id=e.id AND NOT e.retired AND NOT e.id=ANY($2) RETURNING e.id",
    )
    .bind(root)
    .bind(keep.iter().copied().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    for id in old {
        sqlx::query("DELETE FROM dependency WHERE source=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        visibility(tx, id, "delete").await?;
    }
    Ok(())
}

pub async fn write(
    tx: &mut Tx<'_>,
    root: &mut Record,
    links: &[Link],
    active: &mut BTreeSet<Uuid>,
) -> Result<()> {
    let Detail::Anime(series) = &root.detail else {
        return Ok(());
    };
    if series.season_order.is_empty() {
        return Ok(());
    }
    let tmdb = root.ids["tmdb"].clone();
    let native: Option<Json<Vec<Link>>> = if crate::archive::catalog_enabled() {
        let native_id:Option<Uuid>=sqlx::query_scalar("SELECT c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired WHERE c.kind='anime_season' AND c.scheme='tmdb_order' AND c.value=$1").bind(format!("{tmdb}/1")).fetch_optional(&mut **tx).await?;
        if let Some(id) = native_id {
            crate::archive::catalog::transaction_links(tx, id, &root.language)
                .await?
                .map(Json)
        } else {
            None
        }
    } else {
        sqlx::query_scalar(
            "SELECT p.links FROM claim c JOIN projection p USING(entity_id)
          JOIN entity e ON e.id=c.entity_id AND NOT e.retired
          WHERE c.kind='anime_season' AND c.scheme='tmdb_order' AND c.value=$1
          ORDER BY (language=$2) DESC,(language='en-US') DESC,language LIMIT 1",
        )
        .bind(format!("{tmdb}/1"))
        .bind(&root.language)
        .fetch_optional(&mut **tx)
        .await?
    };
    let native = native.map(|x| x.0).unwrap_or_default();
    for (record, mut episodes) in records(root, links, native) {
        let id = record.id;
        if active.insert(id) {
            sqlx::query("DELETE FROM dependency WHERE source=$1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        relations::attach(tx, id, &mut episodes).await?;
        store::save(tx, record, &episodes).await?;
    }
    Ok(())
}

/// The season records of a mapped series, made from its links and those of the
/// provider's first season. The episodes' targets are not yet named.
pub(in crate::catalog) fn records(
    root: &mut Record,
    links: &[Link],
    native: Vec<Link>,
) -> Vec<(Record, Vec<Link>)> {
    let Detail::Anime(series) = &mut root.detail else {
        return Vec::new();
    };
    if series.season_order.is_empty() {
        return Vec::new();
    }
    let tmdb = &root.ids["tmdb"];
    let mut seasons = Vec::new();
    let mut originals: BTreeMap<_, _> = native
        .into_iter()
        .filter(|l| l.relation == "episode")
        .filter_map(|l| Some((l.position?, l)))
        .collect();
    let mut mapped: BTreeMap<_, _> = links
        .iter()
        .filter(|l| l.source.as_deref() == Some("thexem") && l.relation == "placement")
        .filter_map(|l| Some((l.position?, l)))
        .collect();
    for part in &mut series.season_order {
        let Some(id) = links
            .iter()
            .find(|l| {
                l.relation == "season"
                    && l.source.as_deref() == Some("thexem")
                    && l.position == Some(part.season)
            })
            .and_then(|l| l.entity_id)
        else {
            continue;
        };
        part.entity_id = Some(id);
        let mut episodes = Vec::new();
        for n in part.first_episode..=part.last_episode {
            let Some(address) = mapped.remove(&n) else {
                continue;
            };
            let mut item = originals
                .remove(&n)
                .filter(|l| l.target == address.target)
                .unwrap_or_else(|| address.clone());
            item.relation = "episode".into();
            item.position = Some(n - part.first_episode + 1);
            item.placements.clone_from(&address.placements);
            item.placements.push(Placement {
                scheme: "tmdb_order".into(),
                season: 1,
                episode: n.to_string(),
                absolute: Some(n.to_string()),
            });
            episodes.push(item);
        }
        if part.date.is_none() {
            part.date = episodes.first().and_then(|l| l.date.clone());
        }
        let title = format!("Season {}", part.season);
        let mut names = vec![format!("{} {title}", root.title)];
        let mut artwork = Vec::new();
        if let Some(aid) = &part.anidb_id {
            for l in links.iter().filter(|l| {
                l.relation == "entry_title"
                    && l.target
                        .as_ref()
                        .is_some_and(|t| t.value == *aid && t.scheme == "anidb")
            }) {
                names.push(l.title.clone());
                if let Some(path) = &l.image
                    && let Some(img) = root.artwork.iter().find(|a| a.path == *path)
                {
                    let mut image = img.clone();
                    image.category = "poster".into();
                    artwork.push(image);
                }
            }
        }
        let value = format!("{tmdb}/{}", part.season);
        let record = Record {
            watch: None,
            id,
            title,
            language: root.language.clone(),
            ids: Claims::from([("thexem_order".to_owned(), value)]),
            aliases: names,
            artwork,
            date: part.date.clone(),
            original_title: None,
            overview: None,
            genres: root.genres.clone(),
            lyrics: None,
            ratings: vec![],
            metrics: BTreeMap::new(),
            detail: Detail::AnimeSeason(Season {
                anidb_entry: part.anidb_id.clone(),
                series_id: tmdb.clone(),
                number: part.season,
                episode_count: Some(part.episode_count()),
            }),
            evidence: [("season_order".into(), root.evidence["season_order"].clone())].into(),
            counts: BTreeMap::new(),
            policy: root.policy,
        };
        seasons.push((record, episodes));
    }
    seasons
}
