//! A single TMDB season can span several AniDB entries. Accept a split only
//! when every published regular episode has one unambiguous TheXEM address.
use super::super::model::Placement;
use std::collections::BTreeMap;

/// One mapped season: its number and the absolute positions it covers.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::catalog) struct Part {
    pub season: i32,
    pub first: i32,
    pub last: i32,
}

fn place<'a>(places: &'a [Placement], scheme: &str) -> Option<&'a Placement> {
    places.iter().find(|p| p.scheme == scheme)
}

/// The split of a series of `count` episodes, from the TheXEM address of each.
pub(in crate::catalog) fn split(episodes: &[&[Placement]], count: i32) -> Option<Vec<Part>> {
    if !(2..=10_000).contains(&count) {
        return None;
    }
    // Prefer a complete split over a continuous alternate numbering (e.g.
    // Detective Conan). Never switch schemes halfway through an order. A
    // partial split in one scheme does not hide a complete one in the next.
    ["anidb", "scene", "tvdb"]
        .into_iter()
        .find_map(|scheme| by_scheme(episodes, count, scheme))
}

// Scene and AniDB absolute numbers can restart at each cour, so only the TVDB
// absolute number bridges seasons.
fn by_scheme(episodes: &[&[Placement]], count: i32, scheme: &str) -> Option<Vec<Part>> {
    let mut by_number = BTreeMap::new();
    for &places in episodes {
        let tv = place(places, "tvdb")?;
        if tv.season == 0 {
            continue;
        }
        let absolute = tv.absolute.as_deref()?.parse::<i32>().ok()?;
        if absolute > count {
            continue; // An upcoming episode may already have a mapping.
        }
        let order = place(places, scheme)?;
        let episode = order.episode.parse::<i32>().ok()?;
        if by_number
            .insert(absolute, (order.season, episode))
            .is_some()
        {
            return None;
        }
    }
    if by_number.len() != count as usize {
        return None;
    }
    let mut parts = vec![Part {
        season: 1,
        first: 1,
        last: 0,
    }];
    let mut number = 0;
    for absolute in 1..=count {
        let &(season, episode) = by_number.get(&absolute)?;
        let current = parts.last()?.season;
        if season == current + 1 && number > 0 && episode == 1 {
            parts.push(Part {
                season,
                first: absolute,
                last: absolute,
            });
            number = 0;
        }
        number += 1;
        let part = parts.last_mut()?;
        if season != part.season || episode != number {
            return None;
        }
        part.last = absolute;
    }
    (parts.len() > 1).then_some(parts)
}
