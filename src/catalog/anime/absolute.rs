//! Publish TVDB absolute positions that address the series' own seasons. A
//! file named by an absolute number alone can then be placed without a guess.
use super::super::model::*;
use std::collections::BTreeMap;

const SCHEME: &str = "heya_absolute";

// The day number of a `YYYY-MM-DD` date.
fn day(value: Option<&str>) -> Option<i64> {
    let mut parts = value?.get(..10)?.split('-');
    let mut next = || parts.next()?.parse::<i64>().ok();
    let (year, month, day) = (next()?, next()?, next()?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Count years from March, so a leap day ends its year.
    let year = year - i64::from(month < 3);
    let month = (month + 9) % 12;
    Some(365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day)
}

// The regular episodes by TVDB season and number. Each entry names its link
// and its absolute position.
fn addresses(links: &[Link]) -> Option<BTreeMap<(i32, i32), (usize, Option<i32>)>> {
    let mut slots = BTreeMap::new();
    for (index, link) in links.iter().enumerate() {
        if link.relation != "placement" || link.source.as_deref() != Some("tvdb") {
            continue;
        }
        let Some(p) = link.placements.iter().find(|p| p.scheme == "tvdb") else {
            continue;
        };
        if p.season <= 0 {
            continue;
        }
        let episode = p.episode.parse::<i32>().ok()?;
        let absolute = p.absolute.as_deref().and_then(|n| n.parse().ok());
        if slots
            .insert((p.season, episode), (index, absolute))
            .is_some()
        {
            return None;
        }
    }
    Some(slots)
}

/// The positions are unique and complete, and TVDB splits the seasons as the
/// primary provider does: the same season numbers, episode total and first
/// air date of each season, within one day.
fn verified(links: &[Link], count: i32) -> Option<Vec<(usize, i32, i32, i32)>> {
    let seasons: BTreeMap<i32, Option<i64>> = links
        .iter()
        .filter(|l| l.source.as_deref() == Some("tmdb") && l.relation == "season")
        .filter_map(|l| Some((l.position.filter(|n| *n > 0)?, day(l.date.as_deref()))))
        .collect();
    let slots = addresses(links)?;
    if seasons.is_empty() || usize::try_from(count).ok()? != slots.len() {
        return None;
    }
    let (mut season, mut number) = (0, 0);
    let mut rows = Vec::new();
    for (position, (&(s, n), &(index, published))) in (1..).zip(&slots) {
        if s != season {
            if s != season + 1 {
                return None;
            }
            let first = day(links[index].date.as_deref())?;
            if first.abs_diff((*seasons.get(&s)?)?) > 1 {
                return None;
            }
            (season, number) = (s, 0);
        }
        number += 1;
        if n != number || published != Some(position) {
            return None;
        }
        rows.push((index, s, n, position));
    }
    (usize::try_from(season).ok()? == seasons.len()).then_some(rows)
}

pub fn publish(record: &Record, links: &mut [Link]) {
    let Detail::Anime(series) = &record.detail else {
        return;
    };
    // A TheXEM split is its own complete order.
    let (true, Some(count)) = (series.season_order.is_empty(), series.episodes) else {
        return;
    };
    let Some(rows) = verified(links, count) else {
        return;
    };
    for (index, season, episode, absolute) in rows {
        links[index].placements.push(Placement {
            scheme: SCHEME.into(),
            season,
            episode: episode.to_string(),
            absolute: Some(absolute.to_string()),
        });
    }
}
