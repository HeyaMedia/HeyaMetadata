//! Combine repeated cour recommendations before publishing a series.
//! Do not turn a title match or a TV season zero into an identity claim.
use super::super::{
    Tx,
    model::{Link, RecommendationSource, Reference},
};
use anyhow::{Result, ensure};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::catalog) type Mappings = BTreeMap<(String, String), Reference>;

fn mappings(rows: &[Value]) -> Mappings {
    let mut candidates: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for row in rows {
        let tmdb = &row["themoviedb_id"];
        let (kind, id) = match row["type"].as_str() {
            Some("TV" | "ONA")
                if row["season"]["tmdb"].as_i64().is_none_or(|n| n > 0)
                    && tmdb["movie"].is_null() =>
            {
                ("anime", &tmdb["tv"])
            }
            // The mini dump uses a list for movies, including single films.
            // One entry may span several films and cannot then identify one.
            Some("MOVIE") if tmdb["tv"].is_null() => {
                match tmdb["movie"].as_array().map(Vec::as_slice) {
                    Some([movie]) => ("movie", movie),
                    Some(_) => continue,
                    None => ("movie", &tmdb["movie"]),
                }
            }
            _ => continue,
        };
        let Some(id) = id.as_u64().filter(|n| *n > 0) else {
            continue;
        };
        for scheme in ["anilist", "mal"] {
            let Some(entry) = row[format!("{scheme}_id")].as_u64().filter(|n| *n > 0) else {
                continue;
            };
            candidates
                .entry((scheme.to_owned(), entry.to_string()))
                .or_default()
                .insert(Reference {
                    kind: kind.into(),
                    scheme: "tmdb".into(),
                    value: id.to_string(),
                });
        }
    }
    let mut ids: Mappings = candidates
        .into_iter()
        .filter_map(|(key, mut hits)| {
            if hits.len() != 1 {
                return None;
            }
            Some((key, hits.pop_first()?))
        })
        .collect();
    // Include a direct TV lookup for older TMDB records with no AniList
    // counterpart in this particular seed. Never apply it to a movie ID.
    let series: BTreeSet<_> = ids
        .values()
        .filter(|r| r.kind == "anime")
        .cloned()
        .collect();
    for target in series {
        ids.insert(("tmdb".into(), target.value.clone()), target);
    }
    ids
}

// Like the MusicBrainz index, this optional dataset is installed only by
// the explicit importer. Never retain the full upstream file or fetch it on GET.
pub(in crate::catalog) async fn index(pool: &PgPool, rows: &[Value]) -> Result<()> {
    let ids = mappings(rows);
    ensure!(
        !ids.is_empty(),
        "no unambiguous anime recommendation mappings"
    );
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(18293431,5)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS anime_recommendation_ids(
        scheme text NOT NULL, entry text NOT NULL, kind text NOT NULL, tmdb text NOT NULL,
        PRIMARY KEY(scheme,entry))",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM anime_recommendation_ids")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO anime_recommendation_ids(scheme,entry,kind,tmdb)
        SELECT * FROM unnest($1::text[],$2::text[],$3::text[],$4::text[])",
    )
    .bind(ids.keys().map(|k| k.0.as_str()).collect::<Vec<_>>())
    .bind(ids.keys().map(|k| k.1.as_str()).collect::<Vec<_>>())
    .bind(ids.values().map(|v| v.kind.as_str()).collect::<Vec<_>>())
    .bind(ids.values().map(|v| v.value.as_str()).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(in crate::catalog) async fn combine(
    tx: &mut Tx<'_>,
    root: Option<&str>,
    links: &mut Vec<Link>,
) -> Result<()> {
    let ids = load(tx, links.iter()).await?;
    fold(links, &ids, root);
    Ok(())
}

/// The mapped IDs of every recommendation among these links.
pub(in crate::catalog) async fn load<'a>(
    conn: &mut PgConnection,
    links: impl Iterator<Item = &'a Link>,
) -> Result<Mappings> {
    let entries: Vec<_> = links
        .filter(|l| l.relation == "recommendation")
        .filter_map(|l| l.target.as_ref())
        .filter(|t| {
            matches!(t.scheme.as_str(), "anilist" | "mal") || (t.scheme == "tmdb" && t.kind == "tv")
        })
        .map(|t| t.value.as_str())
        .collect();
    let mut ids = Mappings::new();
    if !entries.is_empty()
        && sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('anime_recommendation_ids') IS NOT NULL",
        )
        .fetch_one(&mut *conn)
        .await?
    {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT scheme,entry,kind,tmdb FROM anime_recommendation_ids
             WHERE scheme IN ('anilist','mal','tmdb') AND entry=ANY($1)",
        )
        .bind(entries)
        .fetch_all(&mut *conn)
        .await?;
        for (scheme, entry, kind, value) in rows {
            ids.insert(
                (scheme, entry),
                Reference {
                    kind,
                    scheme: "tmdb".into(),
                    value,
                },
            );
        }
    }
    Ok(ids)
}

pub(in crate::catalog) fn fold(links: &mut Vec<Link>, ids: &Mappings, root: Option<&str>) {
    let mut output: Vec<Link> = Vec::with_capacity(links.len());
    let mut positions = BTreeMap::new();
    let mut seen: BTreeMap<Reference, usize> = BTreeMap::new();
    for mut link in links.drain(..) {
        if link.relation != "recommendation" {
            output.push(link);
            continue;
        }
        let (Some(target), Some(provider)) = (link.target.as_ref(), link.source.clone()) else {
            output.push(link);
            continue;
        };
        let fallback = positions.entry(provider.clone()).or_insert(0_u32);
        *fallback += 1;
        let rank = link
            .position
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .unwrap_or(*fallback);
        let canonical = match target.kind.as_str() {
            "anime" | "tv" => ids
                .get(&(target.scheme.clone(), target.value.clone()))
                .unwrap_or(target),
            _ => target,
        }
        .clone();
        if canonical.kind == "anime"
            && canonical.scheme == "tmdb"
            && Some(canonical.value.as_str()) == root
        {
            continue;
        }
        let evidence = RecommendationSource {
            provider,
            target: target.clone(),
            rank,
            score: link.score,
        };
        let native = target.scheme == "tmdb";
        link.target = Some(canonical.clone());
        let index = *seen.entry(canonical).or_insert(output.len());
        if index == output.len() {
            output.push(link);
        } else if native && output[index].source.as_deref() != Some("tmdb") {
            link.recommendation_sources = std::mem::take(&mut output[index].recommendation_sources);
            output[index] = link;
        }
        let chosen = &mut output[index];
        if let Some(old) = chosen
            .recommendation_sources
            .iter_mut()
            .find(|ev| ev.provider == evidence.provider)
        {
            if evidence.rank < old.rank || (evidence.rank == old.rank && evidence.score > old.score)
            {
                *old = evidence;
            }
        } else {
            chosen.recommendation_sources.push(evidence);
        }
        if let Some(primary) = chosen
            .recommendation_sources
            .iter()
            .find(|s| Some(&s.provider) == chosen.source.as_ref())
        {
            chosen.score = primary.score;
            chosen.position = Some(primary.rank as i32);
        }
    }
    *links = output;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn link(scheme: &str, kind: &str, id: &str, rank: i32, score: f64) -> Link {
        Link {
            relation: "recommendation".into(),
            title: "Noragami".into(),
            source: Some(scheme.into()),
            target: Some(Reference {
                kind: kind.into(),
                scheme: scheme.into(),
                value: id.into(),
            }),
            position: Some(rank),
            score: Some(score),
            ..Default::default()
        }
    }
    #[test]
    fn folds_repeated_provider_entries_and_typed_crosswalks_only() {
        let ids = mappings(&[
            json!({"type":"TV","anilist_id":20447,"mal_id":20507,"themoviedb_id":{"tv":64710}}),
            json!({"type":"OVA","anilist_id":20494,"themoviedb_id":{"tv":64710}}),
            json!({"type":"TV","anilist_id":88,"themoviedb_id":{"tv":64710}}),
            json!({"type":"TV","anilist_id":88,"themoviedb_id":{"tv":1}}),
            json!({"type":"MOVIE","anilist_id":9,"themoviedb_id":{"movie":[64710]}}),
            json!({"type":"MOVIE","anilist_id":10,"themoviedb_id":{"movie":[64710,1234]}}),
        ]);
        assert!(!ids.contains_key(&("anilist".into(), "10".into())));
        let a = link("anilist", "anime", "20447", 6, 433.);
        let mut links = vec![
            link("tmdb", "tv", "64710", 3, 0.),
            link("anilist", "anime", "20447", 6, 36.),
            a.clone(),
            link("anilist", "anime", "20447", 12, 23.),
            link("mal", "anime", "20507", 1, 22.),
            link("anilist", "anime", "20494", 1, 1.),
            link("anilist", "anime", "88", 1, 1.),
            link("tmdb", "movie", "64710", 5, 0.),
            link("anilist", "anime", "9", 5, 3.),
        ];
        fold(&mut links, &ids, None);
        assert_eq!(links.len(), 4);
        assert_eq!(links[0].recommendation_sources.len(), 3);
        assert_eq!(links[0].recommendation_sources[1].score, Some(433.));
        assert_eq!(links[0].recommendation_sources[1].target, a.target.unwrap());
        assert_eq!(links[0].target.as_ref().unwrap().kind, "anime");
        assert_eq!(links[3].target.as_ref().unwrap().kind, "movie");
        assert_eq!(links[3].recommendation_sources.len(), 2);
    }
}
