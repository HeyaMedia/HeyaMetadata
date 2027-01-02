//! AniDB entries that are no season of ours: a part of one, or a series that
//! counts through all of them.
use super::super::{Tx, agreed, anime_sources, crosswalk::day, model::*, save};
use crate::items;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Whether an entry does not begin with the first episode of the series, so that
/// its numbers are not those of our first season: a later part, or a film among
/// the specials.
pub(in crate::catalog) fn elsewhere(links: &[Link], entry: &str) -> bool {
    links
        .iter()
        .filter(|link| link.relation == "cour")
        .filter(|link| link.external_ids.get("anidb").is_some_and(|id| id == entry))
        .filter_map(|link| link.placements.first())
        .any(|place| place.episode != "1" || (place.season != 1 && place.scheme != "absolute"))
}

/// The anime entries of a show that are its regular episodes.
fn regular(links: &[Link]) -> impl Iterator<Item = (&Link, &Placement)> {
    let cours = links.iter().filter(|l| l.relation == "cour");
    cours
        .filter_map(|link| Some((link, link.placements.first()?)))
        .filter(|(_, place)| place.season > 0 || place.scheme == "absolute")
}

/// An episode of ours, or one of an entry.
struct Episode {
    /// Where it stands in the list that it came from.
    at: usize,
    aired: agreed::Aired,
    names: BTreeSet<String>,
}

/// The titles in the form that two lists share. AniDB writes "Won`t".
fn names<'a>(titles: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    let titles = titles.into_iter().map(|title| title.replace('`', "'"));
    titles.filter_map(|title| agreed::name(&title)).collect()
}

/// Which of our episodes are which ones of an entry.
///
/// A run of days says it, where nothing speaks against the days. AniDB counts
/// from the first showing, which can be a week before the one that we have:
/// each day is then that of the episode before. So no title may stand at
/// another episode, and either one title agrees or the first episode of the
/// entry has its day with us too.
///
/// Titles say it where the days are moved, when at least two of a season are as
/// far apart in number and days.
fn same(ours: &[Episode], entry: &[Episode]) -> Vec<(usize, usize)> {
    let alike: Vec<Vec<usize>> = ours
        .iter()
        .map(|one| {
            let found = entry.iter().enumerate();
            let found = found.filter(|(_, other)| !one.names.is_disjoint(&other.names));
            found.map(|(at, _)| at).collect()
        })
        .collect();
    let titled: HashMap<usize, usize> = agreed::pairs(&alike).into_iter().collect();
    let named: HashMap<usize, usize> = titled.iter().map(|(a, b)| (*b, *a)).collect();
    let aired = |list: &[Episode]| -> Vec<(usize, agreed::Aired)> {
        let list = list.iter().enumerate();
        list.map(|(at, episode)| (at, episode.aired)).collect()
    };
    let mut pairs = agreed::runs(&aired(ours), &aired(entry), false);
    let moved = pairs.iter().any(|(a, b)| {
        titled.get(a).is_some_and(|other| other != b)
            || named.get(b).is_some_and(|other| other != a)
    });
    let first = (0..entry.len()).min_by_key(|at| entry[*at].aired.1);
    let agreed = pairs.iter().any(|(a, b)| titled.get(a) == Some(b));
    let started = pairs.iter().any(|pair| Some(pair.1) == first);
    if moved || !(agreed || started) {
        pairs.clear();
    }
    let mut steps = BTreeMap::<(i32, i32, i64), Vec<(usize, usize)>>::new();
    for (&a, &b) in &titled {
        let (one, other) = (ours[a].aired, entry[b].aired);
        let step = (one.0, one.1 - other.1, one.2 - other.2);
        steps.entry(step).or_default().push((a, b));
    }
    for pair in steps.into_values().filter(|s| s.len() > 1).flatten() {
        if !pairs.iter().any(|(a, b)| *a == pair.0 || *b == pair.1) {
            pairs.push(pair);
        }
    }
    let pairs = pairs.into_iter();
    pairs.map(|(a, b)| (ours[a].at, entry[b].at)).collect()
}

/// Give the episodes of a show the IDs that an entry has for them, where days or
/// titles say which ones they are, in place of others that they have. The entry
/// counts from one, whatever part
/// of our seasons it is. `episodes` are those of one answer.
pub(in crate::catalog) async fn episodes(
    tx: &mut Tx<'_>,
    show: i32,
    provider: &str,
    episodes: &[&Link],
) -> Result<u64> {
    let entry = episodes
        .iter()
        .find_map(|link| link.external_ids.get("anidb_parent"));
    let (Some(entry), Some((_, lists))) = (entry, anime_sources::saved(tx, show).await?) else {
        return Ok(0);
    };
    // Days say nothing of a special or a film, which comes out beside a series.
    if !regular(&lists.links).any(|(link, _)| link.external_ids.get("anidb") == Some(entry)) {
        return Ok(0);
    }
    let listed: Vec<Episode> = episodes
        .iter()
        .enumerate()
        .filter(|(_, link)| link.role.as_deref() == Some("regular"))
        .filter_map(|(at, link)| {
            let number = link.placements.first()?.episode.parse().ok()?;
            Some(Episode {
                at,
                aired: (1, number, day(link.date.as_deref()?)?),
                names: names([&link.title]),
            })
        })
        .collect();
    let rows: Vec<(i32, i32, i32, String, Vec<String>, Vec<String>)> = sqlx::query_as(
        "SELECT e.item_id,s.number,e.number,i.date,
           array(SELECT x.value FROM external_ids x
             WHERE x.item_id=e.item_id AND x.provider=$2),
           array_append(array(SELECT t.title FROM titles t
             WHERE t.item_id=i.id AND t.provider<>$2),i.title)
         FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
         WHERE s.show_id=$1 AND s.number>0 AND i.date IS NOT NULL",
    )
    .bind(show)
    .bind(provider)
    .fetch_all(&mut **tx)
    .await?;
    let held: Vec<Episode> = rows
        .iter()
        .enumerate()
        .filter_map(|(at, row)| {
            Some(Episode {
                at,
                aired: (row.1, row.2, day(&row.3)?),
                names: names(&row.5),
            })
        })
        .collect();
    let wanted: Vec<(i32, &Link, &Reference)> = same(&held, &listed)
        .into_iter()
        .filter_map(|(held, listed)| {
            let link = episodes[listed];
            let target = link.target.as_ref()?;
            let known = rows[held].4[..] == [target.value.as_str()];
            (!known).then_some((rows[held].0, link, target))
        })
        .collect();
    let (items_of, values): (Vec<i32>, Vec<&str>) =
        wanted.iter().map(|w| (w.0, w.2.value.as_str())).unzip();
    // An entry was once placed by its numbers alone, wherever it starts. What
    // nobody but this provider knows is an episode that stands there twice, and
    // keeps its ID.
    sqlx::query(
        "WITH want AS (SELECT * FROM unnest($1::int[],$2::text[]) w(id,value))
         DELETE FROM external_ids x USING want w
         WHERE x.kind='episode' AND x.provider=$3
           AND (x.item_id=w.id AND x.value<>w.value AND NOT EXISTS (
               SELECT FROM external_ids h WHERE h.kind='episode' AND h.provider=$3
                 AND h.value=w.value AND h.item_id<>w.id AND NOT EXISTS (
                   SELECT FROM external_ids o WHERE o.item_id=h.item_id
                     AND o.provider NOT IN ($3,'season')))
             OR x.value=w.value AND x.item_id<>w.id
               AND EXISTS (SELECT FROM episodes e JOIN seasons s ON s.item_id=e.season_id
                 WHERE e.item_id=x.item_id AND s.show_id=$4 AND s.number>0)
               AND EXISTS (SELECT FROM external_ids o WHERE o.item_id=x.item_id
                 AND o.provider NOT IN ($3,'season')))",
    )
    .bind(&items_of)
    .bind(&values)
    .bind(provider)
    .bind(show)
    .execute(&mut **tx)
    .await?;
    let given: Vec<i32> = sqlx::query_scalar(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT i,'episode',p,v FROM unnest($1::int[],$2::text[],$3::text[]) w(i,p,v)
         ON CONFLICT DO NOTHING RETURNING item_id",
    )
    .bind(wanted.iter().map(|w| w.0).collect::<Vec<_>>())
    .bind(
        wanted
            .iter()
            .map(|w| w.2.scheme.as_str())
            .collect::<Vec<_>>(),
    )
    .bind(
        wanted
            .iter()
            .map(|w| w.2.value.as_str())
            .collect::<Vec<_>>(),
    )
    .fetch_all(&mut **tx)
    .await?;
    if given.is_empty() {
        return Ok(0);
    }
    items::changed_many(tx, &given).await?;
    let named = wanted.iter().filter(|w| given.contains(&w.0));
    save::named(tx, provider, named.map(|w| (w.0, w.1))).await?;
    Ok(given.len() as u64)
}

/// An entry that is the whole series gives its IDs to the show. The list of
/// AniDB's titles made an item for it while no show held it: that becomes this
/// show, unless anything else is known of it.
pub(in crate::catalog) async fn whole(tx: &mut Tx<'_>, show: i32, links: &[Link]) -> Result<u64> {
    let mut entries = regular(links);
    let (Some((entry, place)), None) = (entries.next(), entries.next()) else {
        return Ok(0);
    };
    if place.scheme != "absolute" || place.episode != "1" {
        return Ok(0);
    }
    let (providers, values): (Vec<&str>, Vec<&str>) = entry
        .external_ids
        .iter()
        .map(|(provider, value)| (provider.as_str(), value.as_str()))
        .unzip();
    let bare: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT x.item_id FROM unnest($2::text[],$3::text[]) w(p,v)
         JOIN external_ids x ON x.kind='show' AND x.provider=w.p AND x.value=w.v
         WHERE x.item_id<>$1
           AND NOT EXISTS (SELECT FROM sources q WHERE q.item_id=x.item_id)
           AND NOT EXISTS (SELECT FROM seasons s WHERE s.show_id=x.item_id)
           AND NOT EXISTS (SELECT FROM external_ids o WHERE o.item_id=x.item_id
             AND (o.provider,o.value) NOT IN (SELECT * FROM unnest($2::text[],$3::text[])))",
    )
    .bind(show)
    .bind(&providers)
    .bind(&values)
    .fetch_all(&mut **tx)
    .await?;
    let mut changed = bare.len() as u64;
    for other in bare {
        items::merge(tx, other, show).await?;
    }
    changed += sqlx::query(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT $1,'show',p,v FROM unnest($2::text[],$3::text[]) w(p,v)
         WHERE NOT EXISTS (SELECT FROM external_ids x
           WHERE x.item_id=$1 AND x.kind='show' AND x.provider=w.p)
         ON CONFLICT DO NOTHING",
    )
    .bind(show)
    .bind(&providers)
    .bind(&values)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Weekly episodes of one season, from a number and a week on.
    fn weekly(first: i32, week: i64, titles: &[&str]) -> Vec<Episode> {
        let titles = titles.iter().enumerate();
        titles
            .map(|(at, title)| Episode {
                at,
                aired: (1, first + at as i32, 7 * (week + at as i64)),
                names: names([&(*title).to_owned()]),
            })
            .collect()
    }

    #[test]
    fn days_pair_an_entry_with_a_part_of_a_season() {
        let ours = weekly(1, 1, &["Dawn", "Noon", "Dusk", "Rain", "Snow"]);
        let entry = weekly(1, 3, &["夕", "雨", "雪"]);
        assert_eq!(same(&ours, &entry), [(2, 0), (3, 1), (4, 2)]);
    }

    #[test]
    fn a_showing_a_week_before_does_not_move_the_episodes() {
        let titles = ["I Won't Go", "Noon", "Dusk", "Rain"];
        let ours = weekly(1, 2, &titles);
        // Each title has its own day a week before, and says which one it is.
        let mut found = same(
            &ours,
            &weekly(1, 1, &["I Won`t Go", "Noon", "Dusk", "Rain"]),
        );
        found.sort();
        assert_eq!(found, [(0, 0), (1, 1), (2, 2), (3, 3)]);
        // Without a title in common nothing says it.
        assert!(same(&ours, &weekly(1, 1, &["朝", "昼", "夕", "雨"])).is_empty());
        // One title that is the same can be chance.
        assert!(same(&ours, &weekly(1, 1, &["朝", "Noon", "夕", "雨"])).is_empty());
    }

    #[test]
    fn a_later_first_day_needs_a_title_that_agrees() {
        let ours = weekly(1, 2, &["Noon", "Dusk", "Rain"]);
        let entry = weekly(1, 1, &["Dawn", "昼", "Dusk", "雨"]);
        assert_eq!(same(&ours, &entry), [(0, 1), (1, 2), (2, 3)]);
    }
}
