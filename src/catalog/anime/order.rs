//! The order that TheXEM gives a show. Its scene seasons count. AniDB's count
//! where the scene knows one season and AniDB several.
use std::collections::{BTreeMap, BTreeSet};

/// A season and a number in it.
pub(in crate::catalog) type Slot = (i32, i32);

/// An episode as its provider and TVDB number it.
#[derive(Clone, Copy, Debug)]
pub(in crate::catalog) struct Listed {
    pub id: i32,
    pub own: Slot,
    pub tvdb: Option<Slot>,
}

/// One row of a map, found by its TVDB number.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::catalog) struct Address {
    pub scene: Option<Slot>,
    pub anidb: Option<Slot>,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::catalog) enum Order {
    /// The map says what TVDB says.
    Same,
    /// Episodes with places of their own would share this one.
    Shared(Slot),
    /// This season would be missing between two others.
    Gap(i32),
    /// The place of each episode that has one.
    Placed(BTreeMap<i32, Slot>),
}

/// Place the episodes of a show as its map does. One that the map does not
/// know keeps TVDB's place. Of a map that clashes, the seasons without a clash
/// are used.
pub(in crate::catalog) fn arrange(episodes: &[Listed], map: &BTreeMap<Slot, Address>) -> Order {
    let seasons = |pick: fn(&Address) -> Option<Slot>| {
        map.values()
            .filter_map(pick)
            .filter(|slot| slot.0 > 0)
            .map(|slot| slot.0)
            .collect::<BTreeSet<_>>()
            .len()
    };
    let (scene, anidb) = (seasons(|a| a.scene), seasons(|a| a.anidb));
    let by_anidb = scene == 0 || (scene == 1 && anidb > 1);
    let mut map: BTreeMap<Slot, Slot> = map
        .iter()
        .filter_map(|(&tvdb, a)| Some((tvdb, if by_anidb { a.anidb } else { a.scene }?)))
        .collect();
    go_on(episodes, &mut map);
    let mut clash = None;
    loop {
        match apply(episodes, &map) {
            Err((slot, seasons)) => {
                clash.get_or_insert(slot);
                // Each round takes at least one season out.
                map.retain(|tvdb, _| !seasons.contains(&tvdb.0));
            }
            Ok(Order::Same) => return clash.map_or(Order::Same, Order::Shared),
            // What is left of a map has to keep the seasons in their order.
            Ok(Order::Placed(placed)) if clash.is_some() && !in_order(episodes, &placed) => {
                return clash.map_or(Order::Same, Order::Shared);
            }
            Ok(order) => return order,
        }
    }
}

fn in_order(episodes: &[Listed], placed: &BTreeMap<i32, Slot>) -> bool {
    let mut shown = BTreeMap::<i32, (i32, i32)>::new();
    for episode in episodes {
        let before = episode.tvdb.unwrap_or(episode.own).0;
        let after = placed.get(&episode.id).unwrap_or(&episode.own).0;
        if before > 0 && after > 0 {
            let range = shown.entry(before).or_insert((after, after));
            *range = (range.0.min(after), range.1.max(after));
        }
    }
    shown
        .values()
        .zip(shown.values().skip(1))
        .all(|(one, next)| one.1 <= next.0)
}

/// Seasons after the end of a map move like the last two that it knows, if
/// both moved whole and equally far.
fn go_on(episodes: &[Listed], map: &mut BTreeMap<Slot, Slot>) {
    let mut shifts = BTreeMap::<i32, Option<i32>>::new();
    for (tvdb, slot) in map.iter().filter(|(tvdb, _)| tvdb.0 > 0) {
        let shift = (slot.1 == tvdb.1 && slot.0 > 0).then_some(slot.0 - tvdb.0);
        shifts
            .entry(tvdb.0)
            .and_modify(|known| *known = known.filter(|_| *known == shift))
            .or_insert(shift);
    }
    let mut last = shifts.iter().rev();
    if let (Some((&end, &Some(shift))), Some((_, &Some(before)))) = (last.next(), last.next())
        && shift == before
        && shift != 0
    {
        for tvdb in episodes.iter().filter_map(|e| e.tvdb) {
            if tvdb.0 > end {
                map.insert(tvdb, (tvdb.0 + shift, tvdb.1));
            }
        }
    }
}

/// The order by this map, or the place that several episodes would share and
/// the TVDB seasons that the map moved there.
fn apply(episodes: &[Listed], map: &BTreeMap<Slot, Slot>) -> Result<Order, (Slot, BTreeSet<i32>)> {
    // A show that its provider keeps in one season is split as TVDB does, too.
    let single = one_season(episodes.iter().map(|e| e.own));
    let mut placed = BTreeMap::new();
    let mut moved = false;
    for episode in episodes {
        let known = episode.tvdb.and_then(|slot| map.get(&slot)).copied();
        let Some(slot) = known.or(episode.tvdb) else {
            continue;
        };
        moved |=
            known.is_some_and(|slot| Some(slot) != episode.tvdb || (single && slot != episode.own));
        placed.insert(episode.id, slot);
    }
    if !moved {
        return Ok(Order::Same);
    }

    let mut held = BTreeMap::<Slot, Vec<&Listed>>::new();
    for episode in episodes {
        // Without a known place it stays where its provider has it.
        let slot = placed.get(&episode.id).copied().unwrap_or(episode.own);
        held.entry(slot).or_default().push(episode);
    }
    let mut taken_out = BTreeSet::new();
    let mut first = None;
    // Episodes that come to a season from another one do not join those that
    // the map leaves there without saying so.
    let left: BTreeSet<i32> = episodes
        .iter()
        .map(|e| e.tvdb.unwrap_or(e.own))
        .filter(|slot| slot.0 > 0 && !map.contains_key(slot))
        .map(|slot| slot.0)
        .collect();
    for (tvdb, slot) in episodes
        .iter()
        .filter_map(|e| Some((e.tvdb?, *map.get(&e.tvdb?)?)))
    {
        if tvdb.0 > 0 && tvdb.0 != slot.0 && left.contains(&slot.0) {
            first.get_or_insert(slot);
            taken_out.insert(tvdb.0);
        }
    }
    for (slot, there) in held {
        if there.len() < 2 {
            continue;
        }
        let before: BTreeSet<Slot> = there.iter().map(|e| e.tvdb.unwrap_or(e.own)).collect();
        let movers: BTreeSet<i32> = there
            .iter()
            .filter_map(|e| e.tvdb)
            .filter(|tvdb| map.get(tvdb).is_some_and(|to| to != tvdb))
            .map(|tvdb| tvdb.0)
            .collect();
        if before.len() > 1 && !movers.is_empty() {
            first.get_or_insert(slot);
            taken_out.extend(movers);
            continue;
        }
        // They shared a place before, so none of them can be told by it.
        for episode in there {
            placed.remove(&episode.id);
        }
    }
    if let Some(slot) = first {
        return Err((slot, taken_out));
    }
    let gaps = |slots: BTreeSet<i32>| -> BTreeSet<i32> {
        let slots: BTreeSet<i32> = slots.into_iter().filter(|n| *n > 0).collect();
        match (slots.first(), slots.last()) {
            (Some(&first), Some(&last)) => (first..last).filter(|n| !slots.contains(n)).collect(),
            _ => BTreeSet::new(),
        }
    };
    let before = gaps(episodes.iter().map(|e| e.tvdb.unwrap_or(e.own).0).collect());
    let after = gaps(
        episodes
            .iter()
            .map(|e| placed.get(&e.id).copied().unwrap_or(e.own).0)
            .collect(),
    );
    if let Some(&season) = after.difference(&before).next() {
        return Ok(Order::Gap(season));
    }
    Ok(Order::Placed(placed))
}

pub(in crate::catalog) fn one_season(own: impl Iterator<Item = Slot>) -> bool {
    own.filter(|slot| slot.0 > 0)
        .map(|slot| slot.0)
        .collect::<BTreeSet<_>>()
        .len()
        == 1
}

/// The seasons of a show under its map.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::catalog) struct Seasons {
    /// Those that need an item of their own.
    pub new: BTreeSet<i32>,
    /// Those that hold the same episodes as the provider's season.
    pub kept: BTreeSet<i32>,
}

/// An episode, its place at its provider and its place by the map.
pub(in crate::catalog) type Row = (i32, Slot, Option<Slot>);

pub(in crate::catalog) fn seasons(rows: &[Row]) -> Seasons {
    let mut provider = BTreeMap::<i32, BTreeSet<i32>>::new();
    let mut shown = BTreeMap::<i32, BTreeSet<i32>>::new();
    for &(id, own, placed) in rows {
        provider.entry(own.0).or_default().insert(id);
        let slot = placed.unwrap_or(own);
        shown.entry(slot.0).or_default().insert(id);
    }
    let mut found = Seasons::default();
    if rows.iter().all(|row| row.2.is_none()) {
        return found;
    }
    for (season, held) in shown.into_iter().filter(|(season, _)| *season > 0) {
        if provider.get(&season) == Some(&held) {
            found.kept.insert(season);
        } else {
            found.new.insert(season);
        }
    }
    found
}

/// One season of a show that its provider keeps in one: its number and the
/// provider's positions that it covers.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::catalog) struct Part {
    pub season: i32,
    pub first: i32,
    pub last: i32,
}

/// The parts, if they follow each other without a gap from the first episode.
pub(in crate::catalog) fn parts(rows: &[Row]) -> Option<Vec<Part>> {
    if !one_season(rows.iter().map(|row| row.1)) {
        return None;
    }
    let regular: BTreeMap<i32, Slot> = rows
        .iter()
        .filter(|row| row.1.0 > 0)
        .map(|&(_, own, placed)| Some((own.1, placed?)))
        .collect::<Option<_>>()?;
    let mut parts: Vec<Part> = Vec::new();
    for (index, (position, (season, number))) in regular.into_iter().enumerate() {
        if position != index as i32 + 1 {
            return None;
        }
        if number == 1 && season == parts.len() as i32 + 1 {
            parts.push(Part {
                season,
                first: position,
                last: position,
            });
        }
        let part = parts.last_mut()?;
        if season != part.season || number != position - part.first + 1 {
            return None;
        }
        part.last = position;
    }
    (parts.len() > 1).then_some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(seasons: &[(i32, i32)]) -> Vec<Listed> {
        let mut found = Vec::new();
        for &(season, count) in seasons {
            for number in 1..=count {
                let own = (season, number);
                let id = found.len() as i32 + 1;
                found.push(Listed {
                    id,
                    own,
                    tvdb: Some(own),
                });
            }
        }
        found
    }

    /// Rows that keep the running order: TVDB's seasons against others.
    fn map(
        tvdb: &[(i32, i32)],
        scene: &[(i32, i32)],
        anidb: &[(i32, i32)],
    ) -> BTreeMap<Slot, Address> {
        let slots =
            |seasons: &[(i32, i32)]| -> Vec<Slot> { show(seasons).iter().map(|e| e.own).collect() };
        let (scene, anidb) = (slots(scene), slots(anidb));
        slots(tvdb)
            .into_iter()
            .enumerate()
            .map(|(i, slot)| {
                (
                    slot,
                    Address {
                        scene: scene.get(i).copied(),
                        anidb: anidb.get(i).copied(),
                    },
                )
            })
            .collect()
    }

    fn counts(order: Order) -> Vec<(i32, usize)> {
        let Order::Placed(placed) = order else {
            panic!("{order:?}")
        };
        let mut found = BTreeMap::<i32, usize>::new();
        for slot in placed.values() {
            *found.entry(slot.0).or_default() += 1;
        }
        found.into_iter().collect()
    }

    fn rows(episodes: &[Listed], order: Order) -> Vec<Row> {
        let Order::Placed(placed) = order else {
            panic!("{order:?}")
        };
        episodes
            .iter()
            .map(|e| (e.id, e.own, placed.get(&e.id).copied()))
            .collect()
    }

    #[test]
    fn anidb_splits_what_the_scene_keeps_in_one_season() {
        let episodes = show(&[(1, 23)]);
        let map = map(&[(1, 23)], &[(1, 23)], &[(1, 11), (2, 12)]);
        assert_eq!(counts(arrange(&episodes, &map)), [(1, 11), (2, 12)]);
        let rows = rows(&episodes, arrange(&episodes, &map));
        assert_eq!(super::seasons(&rows).new, BTreeSet::from([1, 2]));
        let parts = parts(&rows).unwrap();
        assert_eq!((parts[0].first, parts[0].last), (1, 11));
        assert_eq!((parts[1].first, parts[1].last), (12, 23));
    }

    #[test]
    fn scene_seasons_count_before_those_of_anidb() {
        let episodes = show(&[(1, 25), (2, 25)]);
        let map = map(
            &[(1, 25), (2, 25)],
            &[(1, 25), (2, 13), (3, 12)],
            &[(1, 50)],
        );
        let order = arrange(&episodes, &map);
        let rows = rows(&episodes, order);
        // The first season holds what it held, so it needs no item of its own.
        let found = super::seasons(&rows);
        assert_eq!(
            (found.new, found.kept),
            (BTreeSet::from([2, 3]), BTreeSet::from([1]))
        );
        assert_eq!(parts(&rows), None);
        assert_eq!(
            counts(arrange(&episodes, &map)),
            [(1, 25), (2, 13), (3, 12)]
        );
    }

    #[test]
    fn a_map_that_repeats_tvdb_changes_nothing() {
        let same = [(1, 25), (2, 12)];
        assert_eq!(
            arrange(&show(&same), &map(&same, &same, &same)),
            Order::Same
        );
        assert_eq!(arrange(&show(&same), &BTreeMap::new()), Order::Same);
    }

    #[test]
    fn one_season_is_split_as_tvdb_has_it() {
        let mut episodes = show(&[(1, 24)]);
        for episode in &mut episodes[12..] {
            episode.tvdb = Some((2, episode.own.1 - 12));
        }
        let same = [(1, 12), (2, 12)];
        assert_eq!(
            counts(arrange(&episodes, &map(&same, &same, &same))),
            same.map(|s| (s.0, s.1 as usize))
        );
    }

    #[test]
    fn two_episodes_never_come_to_one_place() {
        // The map knows only the second season and calls it the first.
        let episodes = show(&[(1, 10), (2, 10)]);
        let map: BTreeMap<Slot, Address> = (1..=10)
            .map(|n| {
                (
                    (2, n),
                    Address {
                        scene: Some((1, n)),
                        anidb: None,
                    },
                )
            })
            .collect();
        assert_eq!(arrange(&episodes, &map), Order::Shared((1, 1)));
    }

    #[test]
    fn a_season_never_goes_missing() {
        let episodes = show(&[(1, 20), (2, 10), (3, 10)]);
        let mapped = map(&[(1, 20), (2, 10)], &[(1, 30)], &[]);
        assert_eq!(arrange(&episodes, &mapped), Order::Gap(2));
    }

    #[test]
    fn specials_follow_the_map_and_the_rest_keeps_its_place() {
        let episodes = show(&[(0, 2), (1, 12)]);
        let map = BTreeMap::from([(
            (0, 2),
            Address {
                scene: Some((2, 1)),
                anidb: None,
            },
        )]);
        let Order::Placed(placed) = arrange(&episodes, &map) else {
            panic!()
        };
        assert_eq!(
            (placed[&1], placed[&2], placed[&3]),
            ((0, 1), (2, 1), (1, 1))
        );
    }

    #[test]
    fn episodes_that_shared_a_place_before_get_none() {
        let mut episodes = show(&[(1, 24)]);
        episodes[1].tvdb = Some((1, 1));
        let map = map(&[(1, 24)], &[(1, 12), (2, 12)], &[]);
        let Order::Placed(placed) = arrange(&episodes, &map) else {
            panic!()
        };
        assert!(!placed.contains_key(&1) && !placed.contains_key(&2));
        assert_eq!(placed[&13], (2, 1));
    }

    #[test]
    fn seasons_after_the_end_of_a_map_move_on_with_it() {
        let episodes = show(&[(1, 7), (2, 16), (3, 19), (4, 16), (5, 10)]);
        let mapped = map(
            &[(1, 7), (2, 16), (3, 19), (4, 16)],
            &[(1, 23), (2, 19), (3, 16)],
            &[],
        );
        assert_eq!(
            counts(arrange(&episodes, &mapped)),
            [(1, 23), (2, 19), (3, 16), (4, 10)]
        );
    }

    #[test]
    fn seasons_without_a_clash_are_used() {
        let episodes = show(&[(1, 4), (2, 4), (3, 4)]);
        let mut mapped = map(&[(1, 4)], &[(1, 4)], &[]);
        // Two episodes of season 2 are one for the scene; season 3 is reversed.
        mapped.insert(
            (2, 2),
            Address {
                scene: Some((2, 1)),
                anidb: None,
            },
        );
        for n in 1..=4 {
            mapped.insert(
                (3, n),
                Address {
                    scene: Some((3, 5 - n)),
                    anidb: None,
                },
            );
        }
        let Order::Placed(placed) = arrange(&episodes, &mapped) else {
            panic!()
        };
        assert_eq!(
            (placed[&6], placed[&9], placed[&12]),
            ((2, 2), (3, 4), (3, 1))
        );
    }

    #[test]
    fn episodes_do_not_join_a_season_that_the_map_leaves_out() {
        // Season 3 is another series for the provider, unknown to the map.
        let episodes = show(&[(1, 26), (2, 26), (3, 12)]);
        let mut mapped = map(&[(1, 26)], &[(1, 26)], &[]);
        for n in 1..=26 {
            let scene = Some(if n > 13 { (3, n) } else { (2, n) });
            mapped.insert((2, n), Address { scene, anidb: None });
        }
        assert_eq!(arrange(&episodes, &mapped), Order::Shared((3, 14)));
    }
}
