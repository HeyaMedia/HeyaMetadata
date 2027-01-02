//! Episodes that TVDB and another provider both list, with the same title on
//! the same day.
//!
//! TMDB's page of an episode names its TVDB ID, but it is asked only when there
//! is a doubt. Where day and title agree, and in the whole show no other
//! episode of either list does, the kept answers say enough.
//!
//! People enter the ID on that page by hand, sometimes that of the episode
//! before or after. Day and title together count for more than the page, and
//! the page for more than one of the two.
//!
//! Where the lists have no title in common, as with names in two languages, the
//! days alone can say it: see `runs`.
//!
//! TVDB also drops episodes and lists them anew. An ID that is not in the list
//! any more gives way when the list says which one the episode has now.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;

use super::{
    Tx,
    crosswalk::{day, generic, words},
    model::*,
    save,
};
use crate::{items, sources};

/// An episode of the show that another provider than AniDB names.
#[derive(sqlx::FromRow)]
struct Held {
    id: i32,
    season: i32,
    number: i32,
    date: String,
    titles: Vec<String>,
    /// Its TVDB IDs.
    ids: Vec<String>,
}

/// The episodes of a show beside those that TVDB lists.
struct Lists<'a> {
    held: Vec<Held>,
    links: Vec<&'a Link>,
    /// The names of each held episode and of each listed one.
    ours: Vec<BTreeSet<String>>,
    theirs: Vec<BTreeSet<String>>,
    /// For each held episode the listed ones of its day and title.
    agreeing: Vec<Vec<usize>>,
}

/// A title that names one episode, in a form that two providers share. A bare
/// number says no more than the place does, also as `第3話`.
pub(super) fn name(title: &str) -> Option<String> {
    let name = words(title);
    let counted = |c: char| c.is_numeric() || matches!(c, ' ' | '第' | '話' | '回' | '集');
    (!generic(&name) && !name.chars().all(counted)).then_some(name)
}

/// The only partner of each side, when both sides have just one.
pub(super) fn pairs(ours: &[Vec<usize>]) -> Vec<(usize, usize)> {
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

/// Season, number and day of an episode.
pub(super) type Aired = (i32, i32, i64);

/// The regular episodes that are the only ones of their day in both lists, by
/// the keys that they came with.
///
/// One day can agree by chance, or hold the two halves of a double episode. So
/// the pair before or after it has to be as far apart in the numbers. A run
/// does not count when more than one place in it for every four pairs has
/// another day in each list. Where both lists count the same seasons (`alike`),
/// neither does one whose season counts differently in them: one list then
/// lacks an episode, and the days after it are those of its neighbours.
pub(super) fn runs(
    ours: &[(usize, Aired)],
    theirs: &[(usize, Aired)],
    alike: bool,
) -> Vec<(usize, usize)> {
    let mut days = BTreeMap::<i64, (Vec<usize>, Vec<usize>)>::new();
    for (at, (_, (season, _, day))) in ours.iter().enumerate() {
        if *season > 0 {
            days.entry(*day).or_default().0.push(at);
        }
    }
    for (at, (_, (season, _, day))) in theirs.iter().enumerate() {
        if *season > 0 {
            days.entry(*day).or_default().1.push(at);
        }
    }
    // Both seasons, and how far the numbers are apart.
    type Run = (i32, i32, i32);
    let single: Vec<(Run, usize, usize)> = days
        .values()
        .filter_map(|(a, b)| {
            let (&[a], &[b]) = (&a[..], &b[..]) else {
                return None;
            };
            let (one, other) = (ours[a].1, theirs[b].1);
            Some(((one.0, other.0, one.1 - other.1), a, b))
        })
        .collect();
    let mut found = BTreeMap::<Run, Vec<(usize, usize)>>::new();
    for (at, &(run, a, b)) in single.iter().enumerate() {
        let same = |at: usize| single.get(at).is_some_and(|other| other.0 == run);
        if same(at + 1) || at.checked_sub(1).is_some_and(same) {
            found.entry(run).or_default().push((a, b));
        }
    }
    let places = |list: &[(usize, Aired)]| -> HashMap<(i32, i32), i64> {
        let places = list
            .iter()
            .map(|(_, (season, number, day))| ((*season, *number), *day));
        places.collect()
    };
    let (held, listed) = (places(ours), places(theirs));
    found.retain(|&(season, other, apart), pairs| {
        let numbers = || pairs.iter().map(|pair| ours[pair.0].1.1);
        let (first, last) = (numbers().min(), numbers().max());
        let differ = (first.unwrap_or(0)..=last.unwrap_or(-1))
            .filter(|number| {
                let held = held.get(&(season, *number));
                let listed = listed.get(&(other, number - apart));
                held.zip(listed).is_some_and(|(a, b)| a != b)
            })
            .count();
        !(alike && season == other && apart != 0) && differ * 4 <= pairs.len()
    });
    let pairs = found.into_values().flatten();
    pairs.map(|(a, b)| (ours[a].0, theirs[b].0)).collect()
}

impl<'a> Lists<'a> {
    /// `english` holds TVDB's English names by ID.
    async fn read(
        tx: &mut Tx<'_>,
        show: i32,
        listed: &'a [Link],
        english: &HashMap<&str, &String>,
    ) -> Result<Self> {
        let held: Vec<Held> = sqlx::query_as(
            "SELECT i.id,s.number AS season,e.number,i.date,
               array_append(array(SELECT t.title FROM titles t
                 WHERE t.item_id=i.id AND t.provider<>'tvdb'),i.title) AS titles,
               array(SELECT x.value FROM external_ids x
                 WHERE x.item_id=i.id AND x.provider='tvdb') AS ids
             FROM seasons s JOIN episodes e ON e.season_id=s.item_id
             JOIN items i ON i.id=e.item_id
             WHERE s.show_id=$1 AND i.date IS NOT NULL AND EXISTS (SELECT FROM external_ids x
               WHERE x.item_id=i.id AND x.provider NOT IN ('anidb','season'))",
        )
        .bind(show)
        .fetch_all(&mut **tx)
        .await?;
        let (mut links, mut theirs) = (Vec::new(), Vec::new());
        let mut by_day = HashMap::<i64, Vec<usize>>::new();
        for link in listed.iter().filter(|link| link.relation == "placement") {
            let aired = link.date.as_deref().and_then(day);
            let (Some(target), Some(aired)) = (&link.target, aired) else {
                continue;
            };
            let names = english.get(target.value.as_str()).copied();
            let names = names.into_iter().chain([&link.title]);
            by_day.entry(aired).or_default().push(links.len());
            theirs.push(
                names
                    .filter_map(|title| name(title))
                    .collect::<BTreeSet<_>>(),
            );
            links.push(link);
        }
        let ours: Vec<BTreeSet<String>> = held
            .iter()
            .map(|held| held.titles.iter().filter_map(|t| name(t)).collect())
            .collect();
        let near = |held: &Held| {
            let days = day(&held.date).into_iter();
            days.flat_map(|day| day - 1..=day + 1)
        };
        let agreeing = held
            .iter()
            .zip(&ours)
            .map(|(held, names)| {
                near(held)
                    .filter_map(|day| by_day.get(&day))
                    .flatten()
                    .copied()
                    .filter(|at| !names.is_disjoint(&theirs[*at]))
                    .collect()
            })
            .collect();
        Ok(Self {
            held,
            links,
            ours,
            theirs,
            agreeing,
        })
    }

    fn id(&self, listed: usize) -> &'a str {
        let target = self.links[listed].target.as_ref();
        target.map_or("", |target| target.value.as_str())
    }

    /// Whether TVDB gives this ID to an episode with another title than the
    /// held one, and exactly one other has its day and title.
    fn misplaced(&self, held: usize, id: &str) -> bool {
        let Some(listed) = (0..self.links.len()).find(|at| self.id(*at) == id) else {
            return false;
        };
        let (ours, theirs) = (&self.ours[held], &self.theirs[listed]);
        !ours.is_empty()
            && !theirs.is_empty()
            && ours.is_disjoint(theirs)
            && self.agreeing.iter().filter(|a| a.contains(&listed)).count() == 1
    }

    /// The season and number that TVDB gives to a listed episode.
    fn place(&self, listed: usize) -> Option<(i32, i32)> {
        let places = &self.links[listed].placements;
        let place = places.iter().find(|place| place.scheme == "tvdb")?;
        Some((place.season, place.episode.parse().ok()?))
    }

    /// The regular episodes that a run of days pairs, see [`runs`]. A title that
    /// TVDB gives to another episode speaks against a pair, and so does another
    /// part of the same title.
    fn by_day(&self) -> Vec<(usize, usize)> {
        let held: Vec<(usize, Aired)> = self
            .held
            .iter()
            .enumerate()
            .filter_map(|(at, held)| Some((at, (held.season, held.number, day(&held.date)?))))
            .collect();
        let listed: Vec<(usize, Aired)> = self
            .links
            .iter()
            .enumerate()
            .filter_map(|(at, link)| {
                let (season, number) = self.place(at)?;
                Some((at, (season, number, day(link.date.as_deref()?)?)))
            })
            .collect();
        // `hunt 1` of `hunt 2`.
        let whole = |name: &String| {
            let (whole, part) = name.rsplit_once(' ')?;
            part.parse::<u32>().is_ok().then(|| whole.to_owned())
        };
        let elsewhere = |&(held, listed): &(usize, usize)| {
            let (names, listed) = (&self.ours[held], &self.theirs[listed]);
            let parts: BTreeSet<String> = names.iter().filter_map(whole).collect();
            names.is_disjoint(listed)
                && (self.theirs.iter().any(|other| !names.is_disjoint(other))
                    || listed
                        .iter()
                        .filter_map(whole)
                        .any(|whole| parts.contains(&whole)))
        };
        runs(&held, &listed, true)
            .into_iter()
            .filter(|pair| !elsewhere(pair))
            .collect()
    }

    /// The episodes whose TVDB ID is gone from the list, each with the listed
    /// one that it is now: the only one of its day and title, or that at its
    /// place when one of the two agrees. `all` is every ID of the list.
    fn renewed(&self, all: &BTreeSet<&str>) -> Vec<(usize, usize)> {
        let taken: BTreeSet<&str> = self
            .held
            .iter()
            .flat_map(|held| held.ids.iter().map(String::as_str))
            .collect();
        let sure: HashMap<usize, usize> = pairs(&self.agreeing).into_iter().collect();
        let claimed: BTreeSet<usize> = self.agreeing.iter().flatten().copied().collect();
        let mut found = Vec::new();
        for (at, held) in self.held.iter().enumerate() {
            if held.ids.is_empty() || held.ids.iter().any(|id| all.contains(id.as_str())) {
                continue;
            }
            let there = || {
                let listed = self.links.iter().position(|link| {
                    link.placements.iter().any(|place| {
                        place.scheme == "tvdb"
                            && place.season == held.season
                            && place.episode == held.number.to_string()
                    })
                })?;
                let aired = self.links[listed].date.as_deref().and_then(day);
                let near = day(&held.date)
                    .zip(aired)
                    .is_some_and(|(ours, theirs)| ours.abs_diff(theirs) <= 1);
                let named = !self.ours[at].is_disjoint(&self.theirs[listed]);
                // Nothing else may ask for either of them.
                let free = self.agreeing[at].is_empty() && !claimed.contains(&listed);
                (free && (near || named)).then_some(listed)
            };
            if let Some(listed) = sure.get(&at).copied().or_else(there)
                && !taken.contains(self.id(listed))
            {
                found.push((at, listed));
            }
        }
        found
    }
}

/// Whether this TVDB ID, which TMDB names for the episode, is that of another
/// episode of the show by day and title.
pub(super) async fn belongs_elsewhere(
    tx: &mut Tx<'_>,
    show: i32,
    episode: i32,
    id: &str,
    listed: &[Link],
    english: &HashMap<&str, &String>,
) -> Result<bool> {
    let lists = Lists::read(tx, show, listed, english).await?;
    let held = lists.held.iter().position(|held| held.id == episode);
    Ok(held.is_some_and(|held| lists.misplaced(held, id)))
}

/// Give the episodes of a show the TVDB IDs that day and title or a run of days prove, and take
/// back those that these prove wrong. `listed` is what TVDB has aired, `all`
/// every ID that it lists and `english` its English names by ID.
pub(super) async fn identify(
    tx: &mut Tx<'_>,
    show: i32,
    listed: &[Link],
    all: &BTreeSet<&str>,
    english: &HashMap<&str, &String>,
) -> Result<u64> {
    let mut lists = Lists::read(tx, show, listed, english).await?;
    let mut wrong = Vec::new();
    for (at, held) in lists.held.iter().enumerate() {
        let misplaced = held.ids.iter().filter(|id| lists.misplaced(at, id));
        wrong.extend(misplaced.map(|id| (at, id.clone())));
    }
    for (at, id) in &wrong {
        lists.held[*at].ids.retain(|held| held != id);
    }
    let renewed = lists.renewed(all);
    for (at, _) in &renewed {
        let gone = std::mem::take(&mut lists.held[*at].ids);
        wrong.extend(gone.into_iter().map(|id| (*at, id)));
    }
    let wrong: Vec<(i32, String)> = wrong
        .into_iter()
        .map(|(at, id)| (lists.held[at].id, id))
        .collect();
    take_back(tx, &wrong).await?;
    let given = give(tx, &lists, &renewed).await?;
    let mut changed: Vec<i32> = wrong.iter().map(|w| w.0).chain(given).collect();
    if changed.is_empty() {
        return Ok(0);
    }
    changed.sort_unstable();
    changed.dedup();
    let count = changed.len() as u64;
    let seasons: Vec<i32> =
        sqlx::query_scalar("SELECT DISTINCT season_id FROM episodes WHERE item_id=ANY($1)")
            .bind(&changed)
            .fetch_all(&mut **tx)
            .await?;
    changed.extend(seasons);
    changed.push(show);
    items::changed_many(tx, &changed).await?;
    Ok(count)
}

/// What came with a wrong ID goes too: TVDB's number, names and texts.
async fn take_back(tx: &mut Tx<'_>, wrong: &[(i32, String)]) -> Result<()> {
    if wrong.is_empty() {
        return Ok(());
    }
    let (episodes, ids): (Vec<i32>, Vec<&str>) =
        wrong.iter().map(|(at, id)| (*at, id.as_str())).unzip();
    sqlx::query(
        "DELETE FROM external_ids x USING unnest($1::int[],$2::text[]) w(i,v)
         WHERE x.item_id=w.i AND x.kind='episode' AND x.provider='tvdb' AND x.value=w.v",
    )
    .bind(&episodes)
    .bind(ids)
    .execute(&mut **tx)
    .await?;
    for (table, column) in [
        ("episode_numbers", "episode_id"),
        ("titles", "item_id"),
        ("descriptions", "item_id"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE provider='tvdb' AND {column}=ANY($1)"
        )))
        .bind(&episodes)
        .execute(&mut **tx)
        .await?;
    }
    save::choose(tx, &episodes).await?;
    tracing::info!(?wrong, "took back these TVDB IDs");
    Ok(())
}

/// The episodes that got an ID.
async fn give(tx: &mut Tx<'_>, lists: &Lists<'_>, renewed: &[(usize, usize)]) -> Result<Vec<i32>> {
    let (mut episodes, mut ids) = (Vec::new(), Vec::new());
    let mut partners: BTreeSet<(usize, usize)> = pairs(&lists.agreeing).into_iter().collect();
    partners.extend(renewed);
    // Day and title come first, and each side has one partner.
    let (ours, theirs): (BTreeSet<usize>, BTreeSet<usize>) = partners.iter().copied().unzip();
    let days = lists.by_day().into_iter();
    partners.extend(days.filter(|(o, t)| !ours.contains(o) && !theirs.contains(t)));
    for (ours, theirs) in partners {
        if lists.held[ours].ids.is_empty() {
            episodes.push(lists.held[ours].id);
            ids.push(lists.id(theirs));
        }
    }
    if ids.is_empty() {
        return Ok(Vec::new());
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
    let new: BTreeSet<&str> = given.iter().map(|(_, id)| id.as_str()).collect();
    let links: Vec<Link> = lists
        .links
        .iter()
        .filter(|link| {
            let target = link.target.as_ref();
            target.is_some_and(|target| new.contains(target.value.as_str()))
        })
        .map(|link| (*link).clone())
        .collect();
    save::numbered(tx, "tvdb", &links).await?;
    Ok(given.into_iter().map(|g| g.0).collect())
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

    /// Lists of one title for each side: season, number, day of January 2020.
    fn lists<'a>(held: &[(i32, i32, u8, &str)], links: &'a [Link], names: &[&str]) -> Lists<'a> {
        let named = |title: &str| name(title).into_iter().collect::<BTreeSet<_>>();
        Lists {
            held: held
                .iter()
                .map(|(season, number, day, _)| Held {
                    id: season * 100 + number,
                    season: *season,
                    number: *number,
                    date: format!("2020-01-{day:02}"),
                    titles: Vec::new(),
                    ids: Vec::new(),
                })
                .collect(),
            links: links.iter().collect(),
            ours: held.iter().map(|h| named(h.3)).collect(),
            theirs: names.iter().map(|n| named(n)).collect(),
            agreeing: vec![Vec::new(); held.len()],
        }
    }

    fn listed(season: i32, number: i32, day: u8) -> Link {
        Link {
            date: Some(format!("2020-01-{day:02}")),
            placements: vec![Placement {
                scheme: "tvdb".into(),
                season,
                episode: number.to_string(),
                absolute: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_run_of_days_pairs_names_in_two_languages() {
        let links = [
            listed(2, 1, 1),
            listed(2, 2, 8),
            // Two on one day say nothing.
            listed(2, 3, 15),
            listed(2, 4, 15),
            listed(2, 5, 22),
            listed(2, 6, 29),
            listed(0, 1, 30),
        ];
        let held = [
            (1, 13, 1, "Leaving"),
            (1, 14, 8, "Rain"),
            (1, 15, 15, "Snow"),
            (1, 17, 22, "Harbour"),
            // TVDB gives this title to the one before.
            (1, 18, 29, "Lighthouse"),
            (0, 1, 30, "Extra"),
        ];
        let names = ["出発", "雨", "雪", "雲", "Lighthouse", "灯台", "番外"];
        let lists = lists(&held, &links, &names);
        assert_eq!(lists.by_day(), [(0, 0), (1, 1), (3, 4)]);
    }

    #[test]
    fn days_alone_need_a_run_that_fits() {
        let week =
            |season, apart: i32| [1, 2, 3, 4].map(|n| listed(season, n + apart, n as u8 * 7));
        let ours = [1, 2, 3, 4].map(|n| (1, n, n as u8 * 7, ""));
        assert_eq!(lists(&ours, &week(1, 0), &[""; 4]).by_day().len(), 4);
        assert_eq!(lists(&ours, &week(2, 9), &[""; 4]).by_day().len(), 4);
        // The same season counted differently: an episode is missing in one.
        assert_eq!(lists(&ours, &week(1, 1), &[""; 4]).by_day(), []);
        // One day that agrees by chance.
        let lone = [listed(1, 1, 7), listed(1, 2, 8)];
        assert_eq!(lists(&ours, &lone, &[""; 2]).by_day(), []);
        // Two agree, and the two between them do not.
        let mut broken = week(1, 0);
        broken[1] = listed(1, 2, 13);
        broken[2] = listed(1, 3, 20);
        assert_eq!(lists(&ours, &broken, &[""; 4]).by_day(), []);
    }

    #[test]
    fn an_id_that_is_gone_gives_way_to_the_one_at_its_place() {
        let link = |id: &str, episode: i32, date: &str| Link {
            title: format!("Listed {id}"),
            target: Some(Reference {
                kind: "episode".into(),
                scheme: "tvdb".into(),
                value: id.into(),
            }),
            date: Some(date.into()),
            placements: vec![Placement {
                scheme: "tvdb".into(),
                season: 1,
                episode: episode.to_string(),
                absolute: None,
            }],
            ..Default::default()
        };
        let held = |number, date: &str, id: &str| Held {
            id: number,
            season: 1,
            number,
            date: date.into(),
            titles: Vec::new(),
            ids: vec![id.into()],
        };
        let links = [
            link("11", 1, "2020-01-01"),
            link("12", 2, "2020-01-08"),
            link("13", 3, "2020-01-15"),
            link("14", 4, "2020-01-22"),
            link("15", 5, "2020-01-29"),
        ];
        let named = |name: &str| BTreeSet::from([name.to_owned()]);
        let lists = Lists {
            held: vec![
                held(1, "2020-01-01", "1"),
                // Still listed.
                held(2, "2020-01-08", "12"),
                // Neither day nor title.
                held(3, "2021-05-05", "3"),
                // Another episode has the one at its place.
                held(4, "2020-01-22", "4"),
                held(9, "2020-02-01", "14"),
                // The title is enough.
                held(5, "2021-05-05", "5"),
            ],
            links: links.iter().collect(),
            ours: ["a", "b", "c", "d", "x", "e"].map(named).into(),
            theirs: ["A", "B", "C", "D", "e"].map(named).into(),
            agreeing: vec![Vec::new(); 6],
        };
        let all = BTreeSet::from(["11", "12", "13", "14", "15"]);
        assert_eq!(lists.renewed(&all), [(0, 0), (5, 4)]);
        // An episode that is to come is listed too.
        let all = BTreeSet::from(["1", "5", "11", "12", "13", "14", "15"]);
        assert_eq!(lists.renewed(&all), []);
    }

    #[test]
    fn only_single_partners_are_pairs() {
        let ours = [vec![0], vec![1, 2], vec![3], vec![3], vec![], vec![4]];
        assert_eq!(pairs(&ours), [(0, 0), (5, 4)]);
    }
}
