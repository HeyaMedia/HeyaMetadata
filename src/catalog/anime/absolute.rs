//! Publish TVDB absolute positions that address the series' own seasons. A
//! file named by an absolute number alone can then be placed without a guess.
use std::collections::BTreeMap;

pub(in crate::catalog) const SCHEME: &str = "heya_absolute";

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

/// One regular episode as TVDB numbers it.
pub(in crate::catalog) struct Aired<'a> {
    pub episode_id: i32,
    pub season: i32,
    pub episode: i32,
    pub absolute: Option<i32>,
    pub date: Option<&'a str>,
}

/// The positions are unique and complete, and TVDB splits the seasons as the
/// primary provider does: the same season numbers, episode total and first
/// air date of each season, within one day. Returns episode, season, number
/// and position.
pub(in crate::catalog) fn verified(
    aired: &[Aired<'_>],
    seasons: &BTreeMap<i32, Option<&str>>,
    count: i32,
) -> Option<Vec<(i32, i32, i32, i32)>> {
    let mut slots = BTreeMap::new();
    for row in aired.iter().filter(|a| a.season > 0) {
        if slots.insert((row.season, row.episode), row).is_some() {
            return None;
        }
    }
    if seasons.is_empty() || usize::try_from(count).ok()? != slots.len() {
        return None;
    }
    let (mut season, mut number) = (0, 0);
    let mut rows = Vec::new();
    for (position, (&(s, n), row)) in (1..).zip(&slots) {
        if s != season {
            if s != season + 1 {
                return None;
            }
            let first = day(row.date)?;
            if first.abs_diff(day(*seasons.get(&s)?)?) > 1 {
                return None;
            }
            (season, number) = (s, 0);
        }
        number += 1;
        if n != number || row.absolute != Some(position) {
            return None;
        }
        rows.push((row.episode_id, s, n, position));
    }
    (usize::try_from(season).ok()? == seasons.len()).then_some(rows)
}
