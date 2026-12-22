//! A single TMDB season can span several AniDB entries. Accept a split only
//! when every published regular episode has one unambiguous TheXEM address.
use super::super::model::*;
use std::collections::BTreeMap;

fn place<'a>(link: &'a Link, scheme: &str) -> Option<&'a Placement> {
    link.placements.iter().find(|p| p.scheme == scheme)
}

// Keep the index of the actual mapping row. Scene and AniDB absolute numbers
// can restart at each cour, so only the TVDB absolute number bridges seasons.
fn mapping(links: &[Link], count: i32) -> Option<Vec<(usize, i32, i32)>> {
    if !(2..=10_000).contains(&count) {
        return None;
    }
    // Prefer a complete split over a continuous alternate numbering (e.g.
    // Detective Conan). Never switch schemes halfway through an order. A
    // partial split in one scheme does not hide a complete one in the next.
    ["anidb", "scene", "tvdb"]
        .into_iter()
        .find_map(|scheme| split(links, count, scheme))
}

fn split(links: &[Link], count: i32, scheme: &str) -> Option<Vec<(usize, i32, i32)>> {
    let mut by_number = BTreeMap::new();
    for (index, link) in links.iter().enumerate() {
        if link.source.as_deref() != Some("thexem") || link.relation != "placement" {
            continue;
        }
        let tv = place(link, "tvdb")?;
        if tv.season == 0 {
            continue;
        }
        let absolute = tv.absolute.as_deref()?.parse::<i32>().ok()?;
        if absolute > count {
            continue; // An upcoming episode may already have a mapping.
        }
        let order = place(link, scheme)?;
        let episode = order.episode.parse::<i32>().ok()?;
        if by_number
            .insert(absolute, (index, order.season, episode))
            .is_some()
        {
            return None;
        }
    }
    let (mut season, mut number) = (1, 0);
    for abs in 1..=count {
        let &(_, s, n) = by_number.get(&abs)?;
        if s == season + 1 && number > 0 && n == 1 {
            season = s;
            number = 0;
        }
        number += 1;
        if s != season || n != number {
            return None;
        }
    }
    (season > 1 && by_number.len() == count as usize).then(|| by_number.into_values().collect())
}

pub fn apply(record: &mut Record, links: &mut Vec<Link>) {
    let Detail::Anime(series) = &mut record.detail else {
        return;
    };
    let (Some(1), Some(count), Some(tmdb)) =
        (series.seasons, series.episodes, record.ids.get("tmdb"))
    else {
        return;
    };
    let Some(rows) = mapping(links, count) else {
        return;
    };
    let mut entries = BTreeMap::new();
    let mut covers = BTreeMap::new();
    for link in links.iter() {
        if link.relation == "cour"
            && let Some(tv) = place(link, "tvdb")
            && let Some(aid) = link.external_ids.get("anidb")
        {
            entries
                .entry((tv.season, tv.episode.clone()))
                .and_modify(|candidate: &mut Option<String>| {
                    if candidate.as_ref() != Some(aid) {
                        *candidate = None;
                    }
                })
                .or_insert_with(|| Some(aid.clone()));
        }
        if let Some(target) = link.target.as_ref().filter(|t| t.scheme == "anidb")
            && matches!(link.role.as_deref(), Some("TV" | "TV Series"))
            && matches!(link.relation.as_str(), "entry_title" | "franchise")
        {
            let (date, poster) = covers.entry(target.value.clone()).or_insert((None, None));
            if date.is_none() {
                date.clone_from(&link.date);
            }
            if poster.is_none() {
                poster.clone_from(&link.image);
            }
        }
    }
    let mut ranges: Vec<SeasonRange> = Vec::new();
    for (offset, &(index, season, episode)) in rows.iter().enumerate() {
        let absolute = offset as i32 + 1;
        if episode == 1 {
            let tv = place(&links[index], "tvdb").unwrap();
            let aid = entries.remove(&(tv.season, tv.episode.clone())).flatten();
            let (date, poster) = aid
                .as_ref()
                .and_then(|id| covers.get(id))
                .cloned()
                .unwrap_or_default();
            ranges.push(SeasonRange {
                entity_id: None,
                season,
                first_episode: absolute,
                last_episode: absolute,
                anidb_id: aid,
                date,
                poster,
            });
        } else if let Some(range) = ranges.last_mut() {
            range.last_episode = absolute;
        }
        let link = &mut links[index];
        link.placements.push(Placement {
            scheme: "thexem".into(),
            season,
            episode: episode.to_string(),
            absolute: Some(absolute.to_string()),
        });
        link.target = Some(Reference {
            kind: "anime_episode".into(),
            scheme: "tmdb_order".into(),
            value: format!("{tmdb}/1/{absolute}"),
        });
        link.position = Some(absolute);
    }
    // The source is sorted by text episode numbers. Store numeric order
    // before applying API pagination, leaving other providers undisturbed.
    for block in links.chunk_by_mut(|a, b| a.source == b.source) {
        if block[0].source.as_deref() == Some("thexem") {
            block.sort_by_key(|l| (l.position.is_none(), l.position));
        }
    }
    for link in links
        .iter_mut()
        .filter(|l| l.relation == "season" && l.position == Some(1))
    {
        link.relation = "source_season".into();
    }
    for part in &ranges {
        links.push(Link {
            source: Some("thexem".into()),
            relation: "season".into(),
            title: format!("Season {}", part.season),
            position: Some(part.season),
            date: part.date.clone(),
            image: part.poster.clone(),
            target: Some(Reference {
                kind: "anime_season".into(),
                scheme: "thexem_order".into(),
                value: format!("{tmdb}/{}", part.season),
            }),
            ..Default::default()
        });
    }
    series.seasons = Some(ranges.len() as i32);
    series.season_order = ranges;
    record.evidence.insert(
        "season_order".into(),
        Evidence {
            source: "thexem".into(),
            language: None,
            rule: "tvdb_absolute".into(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Vec<Link> {
        let mut links = crate::catalog::anime::xem("9", &json!({"result":"success", "data":[
            {"tvdb":{"season":1,"episode":1,"absolute":1},"anidb":{"season":1,"episode":1,"absolute":1}},
            {"tvdb":{"season":1,"episode":2,"absolute":2},"anidb":{"season":2,"episode":1,"absolute":1}},
            {"tvdb":{"season":1,"episode":3,"absolute":3},"anidb":{"season":2,"episode":2,"absolute":2}},
            {"tvdb":{"season":0,"episode":1,"absolute":0},"anidb":{"season":0,"episode":1}}
        ]})).unwrap().links;
        for l in &mut links {
            l.source = Some("thexem".into());
        }
        links.reverse();
        links
    }

    #[test]
    fn splits_only_contiguous_unique_regular_episodes() {
        let mut links = sample();
        let rows = mapping(&links, 2).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1, 2);
        assert_eq!(mapping(&links, 3).unwrap()[2].2, 2);
        assert!(mapping(&links, 4).is_none());
        let index = rows[1].0;
        links.push(links[index].clone());
        assert!(mapping(&links, 3).is_none());
        links.pop();
        links[index]
            .placements
            .iter_mut()
            .find(|p| p.scheme == "anidb")
            .unwrap()
            .episode = "1.5".into();
        assert!(mapping(&links, 3).is_none());
    }
}
