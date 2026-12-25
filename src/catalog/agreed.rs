//! Episodes that TVDB and another provider both list, with the same title on
//! the same day.
//!
//! TMDB's page of an episode names its TVDB ID, but it is asked only when there
//! is a doubt. Where day and title agree, and in the whole show no other
//! episode of either list does, the kept answers say enough.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;

use super::{
    Tx,
    crosswalk::{day, generic, words},
    model::*,
    save,
};
use crate::{items, sources};

#[derive(sqlx::FromRow)]
struct Held {
    id: i32,
    date: String,
    titles: Vec<String>,
    /// Whether its TVDB ID is known.
    known: bool,
}

/// A title that names one episode, in a form that two providers share. A bare
/// number says no more than the place does, also as `第3話`.
fn name(title: &str) -> Option<String> {
    let name = words(title);
    let counted = |c: char| c.is_numeric() || matches!(c, ' ' | '第' | '話' | '回' | '集');
    (!generic(&name) && !name.chars().all(counted)).then_some(name)
}

/// The only partner of each side, when both sides have just one.
fn pairs(ours: &[Vec<usize>]) -> Vec<(usize, usize)> {
    let mut wanted = HashMap::<usize, usize>::new();
    for other in ours.iter().flatten() {
        *wanted.entry(*other).or_default() += 1;
    }
    let single = ours
        .iter()
        .enumerate()
        .filter_map(|(i, found)| match found[..] {
            [other] if wanted[&other] == 1 => Some((i, other)),
            _ => None,
        });
    single.collect()
}

/// Give the episodes of a show the TVDB IDs that day and title prove. `listed`
/// is what TVDB has aired, `english` its English names by ID.
pub(super) async fn identify(
    tx: &mut Tx<'_>,
    show: i32,
    listed: &[Link],
    english: &HashMap<&str, &String>,
) -> Result<u64> {
    let held: Vec<Held> = sqlx::query_as(
        "SELECT i.id,i.date,
           array_append(array(SELECT t.title FROM titles t
             WHERE t.item_id=i.id AND t.provider<>'tvdb'),i.title) AS titles,
           EXISTS (SELECT FROM external_ids x WHERE x.item_id=i.id AND x.provider='tvdb') AS known
         FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
         WHERE s.show_id=$1 AND i.date IS NOT NULL AND EXISTS (SELECT FROM external_ids x
           WHERE x.item_id=i.id AND x.provider NOT IN ('anidb','season'))",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_day = HashMap::<i64, Vec<(usize, &str, BTreeSet<String>)>>::new();
    for (at, link) in listed.iter().enumerate() {
        let (Some(target), Some(aired)) = (&link.target, link.date.as_deref().and_then(day)) else {
            continue;
        };
        let id = target.value.as_str();
        let names = english.get(id).copied().into_iter().chain([&link.title]);
        let names = names.filter_map(|title| name(title)).collect();
        by_day.entry(aired).or_default().push((at, id, names));
    }
    let agreeing: Vec<Vec<usize>> = held
        .iter()
        .map(|held| {
            let names: BTreeSet<String> = held.titles.iter().filter_map(|t| name(t)).collect();
            let near = day(&held.date)
                .into_iter()
                .flat_map(|day| day - 1..=day + 1);
            near.filter_map(|day| by_day.get(&day))
                .flatten()
                .filter(|(_, _, theirs)| !names.is_disjoint(theirs))
                .map(|(at, ..)| *at)
                .collect()
        })
        .collect();
    let (mut episodes, mut ids) = (Vec::new(), Vec::new());
    for (ours, theirs) in pairs(&agreeing) {
        if let (false, Some(target)) = (held[ours].known, &listed[theirs].target) {
            episodes.push(held[ours].id);
            ids.push(target.value.as_str());
        }
    }
    if ids.is_empty() {
        return Ok(0);
    }
    // An ID that another episode holds stays there.
    let given: Vec<(i32, String)> = sqlx::query_as(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT i,'episode','tvdb',v FROM unnest($1::int[],$2::text[]) w(i,v)
         ON CONFLICT DO NOTHING RETURNING item_id,value",
    )
    .bind(episodes)
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    if given.is_empty() {
        return Ok(0);
    }
    let new: BTreeSet<&str> = given.iter().map(|(_, id)| id.as_str()).collect();
    let is_new = |link: &&Link| {
        let id = link.target.as_ref().map(|t| t.value.as_str());
        id.is_some_and(|id| new.contains(id))
    };
    let links: Vec<Link> = listed.iter().filter(is_new).cloned().collect();
    save::numbered(tx, "tvdb", &links).await?;
    let mut changed: Vec<i32> =
        sqlx::query_scalar("SELECT DISTINCT season_id FROM episodes WHERE item_id=ANY($1)")
            .bind(given.iter().map(|g| g.0).collect::<Vec<_>>())
            .fetch_all(&mut **tx)
            .await?;
    changed.push(show);
    changed.extend(given.iter().map(|g| g.0));
    items::changed_many(tx, &changed).await?;
    Ok(given.len() as u64)
}

/// TMDB's own page of an episode names its TVDB ID, which counts for more than
/// day and title. Make room for it, unless the page of another episode names it
/// too.
pub(super) async fn give_way(tx: &mut Tx<'_>, episode: i32, id: &str) -> Result<()> {
    let taken = concat!(
        "SELECT EXISTS (SELECT FROM external_ids x JOIN sources q ON q.item_id=x.item_id
           WHERE x.kind='episode' AND x.provider='tvdb' AND x.value=$2 AND x.item_id<>$1
             AND q.provider='tmdb' AND q.section IN ('episode','anime_episode') AND ",
        sources::has_answer!("q"),
        ")"
    );
    let taken: bool = sqlx::query_scalar(taken)
        .bind(episode)
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    if taken {
        return Ok(());
    }
    let former: Vec<(i32, String)> = sqlx::query_as(
        "DELETE FROM external_ids WHERE kind='episode' AND provider='tvdb'
           AND (item_id=$1)<>(value=$2) AND (item_id=$1 OR value=$2)
         RETURNING item_id,value",
    )
    .bind(episode)
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    if former.is_empty() {
        return Ok(());
    }
    let changed: Vec<i32> = former.iter().map(|f| f.0).collect();
    sqlx::query("DELETE FROM episode_numbers WHERE provider='tvdb' AND episode_id=ANY($1)")
        .bind(&changed)
        .execute(&mut **tx)
        .await?;
    tracing::info!(
        episode,
        id,
        ?former,
        "the page of TMDB names another TVDB episode"
    );
    items::changed_many(tx, &changed).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_number_is_no_name() {
        for title in ["", "Episode 5", "第3話", "第 12 回", "7", "TBA", "Part 2"] {
            assert_eq!(name(title), None, "{title}");
        }
        assert_eq!(name("The Hunt, Part 2"), name("Hunt (2)"));
        assert_ne!(name("The Hunt (1)"), name("The Hunt (2)"));
        assert_ne!(name("第3話 出発"), None);
    }

    #[test]
    fn only_single_partners_are_pairs() {
        let ours = [vec![0], vec![1, 2], vec![3], vec![3], vec![], vec![4]];
        assert_eq!(pairs(&ours), [(0, 0), (5, 4)]);
    }
}
