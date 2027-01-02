//! Episodes that only TVDB has, in seasons that another provider numbers.
//!
//! TVDB and TMDB can count differently, so a TVDB episode takes a place only
//! when nothing speaks against it. Whatever another provider names stays.
//!
//! TMDB often has such an episode at another place, mostly as a special. Its own
//! page there names the TVDB ID, and TVDB's number is then a second one of the
//! same episode. A name or a day only tells which page to ask.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

use super::{
    Tx,
    crosswalk::{day, generic, words},
    enrichment,
    model::*,
    save,
};
use crate::{items, movies::SourceKey, sources};

/// An episode of the show that is there already.
#[derive(sqlx::FromRow)]
struct Held {
    season: i32,
    number: i32,
    id: i32,
    date: Option<String>,
    title: String,
    /// Whether another provider than AniDB names it.
    named: bool,
    /// Whether its TVDB ID is known.
    known: bool,
}

/// A place that a TVDB episode may take.
struct Free<'a> {
    season: i32,
    link: &'a Link,
    /// An AniDB special of another day that stands there by its number alone.
    special: Option<i32>,
}

/// What TVDB lists of a show, by its kept answers.
struct Listing {
    series: String,
    /// Every ID of an episode.
    all: BTreeSet<String>,
    /// The episodes with a place and a day, without specials that are to come.
    links: Vec<Link>,
    today: i64,
}

impl Listing {
    /// A day that is to come proves no episode of another provider.
    fn past(&self) -> Vec<Link> {
        let aired = |link: &&Link| link.date.as_deref().and_then(day) <= Some(self.today);
        self.links.iter().filter(aired).cloned().collect()
    }

    fn all(&self) -> BTreeSet<&str> {
        self.all.iter().map(String::as_str).collect()
    }
}

/// The listing of a show. `source` is the answer that is being saved.
async fn listing(tx: &mut Tx<'_>, show: i32, source: i32) -> Result<Option<Listing>> {
    // Until every page of TMDB is read, a place only looks empty.
    let kept: Option<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.section,s.key,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         WHERE s.item_id=$1 AND s.provider='tvdb' AND s.section IN ('tv','anime')
           AND s.key !~ '/' AND NOT EXISTS (
             SELECT FROM seasons n JOIN external_ids x ON x.item_id=n.item_id
               AND x.provider='tmdb_order'
             WHERE n.show_id=$1 AND NOT EXISTS (SELECT FROM sources p
               WHERE p.provider='tmdb' AND p.section IN ('season','anime_season')
                 AND p.key=x.value AND (p.id=$2 OR p.checked_at IS NOT NULL)))
         ORDER BY s.checked_at DESC NULLS LAST LIMIT 1",
    )
    .bind(show)
    .bind(source)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((section, series, body)) = kept else {
        return Ok(None);
    };
    let Some(mut facts) = read(&section, &series, &body)? else {
        return Ok(None);
    };
    let newer = newer(tx, show, &series).await?;
    renew(&mut facts.links, newer);
    let since = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86_400;
    let today = day("1970-01-01").unwrap_or_default() + since as i64;
    let all: BTreeSet<String> = facts
        .links
        .iter()
        .filter(|link| link.relation == "placement")
        .filter_map(|link| Some(link.target.as_ref()?.value.clone()))
        .collect();
    let links: Vec<Link> = facts
        .links
        .into_iter()
        .filter_map(|mut link| {
            let place = link.placements.iter().find(|p| p.scheme == "tvdb")?;
            link.position = Some(place.episode.parse().ok()?);
            let aired = day(link.date.as_deref()?)?;
            // A special that is only announced has no number to rely on.
            (link.relation == "placement" && (aired <= today || place.season > 0)).then_some(link)
        })
        .collect();
    Ok((!links.is_empty()).then_some(Listing {
        series,
        all,
        links,
        today,
    }))
}

/// Pair the episodes of a show with those that TVDB lists, and nothing more.
/// What TVDB calls each of them comes back by ID.
pub(super) async fn pair(tx: &mut Tx<'_>, show: i32) -> Result<HashMap<String, String>> {
    let Some(listing) = listing(tx, show, 0).await? else {
        return Ok(HashMap::new());
    };
    let pages = pages(tx, show, &listing.series).await?;
    let english = english(&pages);
    super::agreed::identify(tx, show, &listing.past(), &listing.all(), &english).await?;
    let named = listing.links.iter().filter_map(|link| {
        let place = link.placements.iter().find(|p| p.scheme == "tvdb")?;
        let day = link.date.as_deref().unwrap_or("no day");
        let said = format!(
            "TVDB has S{}E{} {day} “{}”",
            place.season, place.episode, link.title
        );
        Some((link.target.as_ref()?.value.clone(), said))
    });
    Ok(named.collect())
}

/// Fill the empty places of a show from its kept TVDB answer. `source` is the
/// answer that is being saved.
pub(super) async fn fill(tx: &mut Tx<'_>, show: i32, source: i32) -> Result<u64> {
    let Some(listing) = listing(tx, show, source).await? else {
        return Ok(0);
    };
    let (listed, series, today) = (&listing.links, &listing.series, listing.today);
    let corrected = announced(tx, show, listed, today).await?;
    let pages = pages(tx, show, series).await?;
    let english = english(&pages);
    let past = listing.past();
    let agreed = super::agreed::identify(tx, show, &past, &listing.all(), &english).await?;
    let (free, ask) = free(tx, show, listed, &english).await?;
    enrichment::episodes(tx, &ask).await?;
    let mut filled = corrected + agreed;
    let mut seasons: Vec<i32> = free.iter().map(|f| f.season).collect();
    seasons.dedup();
    for special in free.iter().filter_map(|f| f.special) {
        move_out(tx, special).await?;
    }
    for season in seasons {
        let links: Vec<&Link> = free
            .iter()
            .filter(|f| f.season == season)
            .map(|f| f.link)
            .collect();
        let added = save::episodes(tx, "tvdb", season, &links).await?;
        if added > 0 {
            items::changed(tx, season).await?;
        }
        filled += added;
    }
    if filled > 0 {
        items::changed(tx, show).await?;
        filled += translated(tx, &pages).await?;
    }
    Ok(filled)
}

/// The episodes in the lists that were read after the series itself. A list is
/// kept for its names in one language, but it also has each number and day.
async fn newer(tx: &mut Tx<'_>, show: i32, series: &str) -> Result<Vec<Link>> {
    let kept: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.section,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         JOIN sources m ON m.item_id=s.item_id AND m.provider='tvdb' AND m.section=s.section
           AND m.key=$3 AND s.checked_at>m.checked_at
         WHERE s.item_id=$1 AND s.provider='tvdb' AND starts_with(s.key,$2)
         ORDER BY s.checked_at,s.id",
    )
    .bind(show)
    .bind(format!("{series}{}", super::translations::PART))
    .bind(series)
    .fetch_all(&mut **tx)
    .await?;
    let mut links = Vec::new();
    for (section, body) in kept {
        let body: serde_json::Value = serde_json::from_slice(&sources::unpack(&body)?)?;
        let episodes = body["data"]["episodes"].as_array().into_iter().flatten();
        links.extend(episodes.filter_map(|episode| {
            let number = |field: &str| i32::try_from(episode[field].as_i64()?).ok();
            super::tvdb::placement(
                episode,
                series,
                number("seasonNumber")?,
                number("number")?,
                section == "anime",
            )
        }));
    }
    Ok(links)
}

/// A newer list adds episodes and says their present number and day. Names stay,
/// as a list is in one language. A list has one page of many, so what it does
/// not name is no less there.
fn renew(links: &mut Vec<Link>, newer: Vec<Link>) {
    for link in newer {
        let Some(value) = link.target.as_ref().map(|target| target.value.clone()) else {
            continue;
        };
        let held = links.iter_mut().find(|held| {
            held.relation == "placement"
                && held
                    .target
                    .as_ref()
                    .is_some_and(|target| target.value == value)
        });
        match held {
            Some(held) => {
                held.placements = link.placements;
                held.date = link.date.or(held.date.take());
            }
            None => links.push(link),
        }
    }
}

/// How long after its day an announced episode can still be corrected. TVDB is
/// asked again within this time.
const SETTLED: i64 = 60;

/// Before an episode airs, its number, day and name can change. What TVDB alone
/// announced follows its present answer, and goes when that has it no more.
async fn announced(tx: &mut Tx<'_>, show: i32, listed: &[Link], today: i64) -> Result<u64> {
    let held: Vec<(i32, i32, i32, i32, Option<String>, String)> = sqlx::query_as(
        "SELECT i.id,s.item_id,s.number,e.number,i.date,x.value
         FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
         JOIN external_ids x ON x.item_id=i.id AND x.provider='tvdb'
         WHERE s.show_id=$1 AND s.number>0 AND NOT EXISTS (SELECT FROM external_ids o
           WHERE o.item_id=i.id AND o.provider<>'tvdb')",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let now: HashMap<&str, &Link> = listed
        .iter()
        .filter_map(|link| Some((link.target.as_ref()?.value.as_str(), link)))
        .collect();
    let (mut stay, mut gone, mut seasons) = (Vec::new(), Vec::new(), BTreeSet::new());
    for (id, season, number, episode, date, tvdb) in &held {
        let recent = date.as_deref().and_then(day);
        if recent.is_none_or(|day| day < today - SETTLED) {
            continue;
        }
        let place = |link: &Link| Some((link.placements.first()?.season, link.position?));
        match now.get(tvdb.as_str()) {
            Some(link) if place(link) == Some((*number, *episode)) => stay.push((*id, *link)),
            _ => {
                gone.push(*id);
                seasons.insert(*season);
            }
        }
    }
    let changed = save::named(tx, "tvdb", stay.into_iter()).await?;
    if !gone.is_empty() {
        sqlx::query("DELETE FROM items WHERE id=ANY($1)")
            .bind(&gone)
            .execute(&mut **tx)
            .await?;
        seasons.insert(show);
        let seasons: Vec<i32> = seasons.into_iter().collect();
        items::changed_many(tx, &seasons).await?;
    }
    Ok(changed + gone.len() as u64)
}

/// TMDB just said which TVDB episode this one is. Give it the number that TVDB
/// has for it.
pub(super) async fn number(tx: &mut Tx<'_>, episode: i32) -> Result<u64> {
    let kept: Option<(String, String, Vec<u8>, String)> = sqlx::query_as(
        "SELECT q.section,q.key,a.body,x.value FROM episodes e
         JOIN seasons s ON s.item_id=e.season_id
         JOIN external_ids x ON x.item_id=e.item_id AND x.provider='tvdb'
         JOIN sources q ON q.item_id=s.show_id AND q.provider='tvdb'
           AND q.section IN ('tv','anime') AND q.key !~ '/'
         JOIN answers a ON a.source_id=q.id
         WHERE e.item_id=$1 AND NOT EXISTS (SELECT FROM episode_numbers n
           WHERE n.episode_id=e.item_id AND n.provider='tvdb')
         ORDER BY q.checked_at DESC NULLS LAST LIMIT 1",
    )
    .bind(episode)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((section, series, body, id)) = kept else {
        return Ok(0);
    };
    let Some(mut facts) = read(&section, &series, &body)? else {
        return Ok(0);
    };
    facts
        .links
        .retain(|link| link.target.as_ref().is_some_and(|t| t.value == id));
    let numbered = save::numbered(tx, "tvdb", &facts.links).await?;
    if numbered > 0 {
        // The numbers of its episodes are read with the show.
        let show = "SELECT s.show_id FROM episodes e JOIN seasons s ON s.item_id=e.season_id
             WHERE e.item_id=$1";
        let show: i32 = sqlx::query_scalar(show)
            .bind(episode)
            .fetch_one(&mut **tx)
            .await?;
        items::changed(tx, show).await?;
    }
    Ok(numbered)
}

fn read(section: &str, key: &str, body: &[u8]) -> Result<Option<Facts>> {
    let key = SourceKey::new("tvdb", section, key, "und");
    let body = serde_json::from_slice(&sources::unpack(body)?)?;
    Ok(super::episodic::tvdb(&key, &body))
}

/// Which of these episodes have a place that is theirs to take, by season, and
/// which episodes at other places may be one of them.
async fn free<'a>(
    tx: &mut Tx<'_>,
    show: i32,
    listed: &'a [Link],
    english: &HashMap<&str, &String>,
) -> Result<(Vec<Free<'a>>, Vec<i32>)> {
    let seasons: HashMap<i32, i32> =
        sqlx::query_as::<_, (i32, i32)>("SELECT number,item_id FROM seasons WHERE show_id=$1")
            .bind(show)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect();
    let held: Vec<Held> = sqlx::query_as(
        "SELECT s.number AS season,e.number,i.id,i.date,i.title,
           EXISTS (SELECT FROM external_ids x WHERE x.item_id=i.id
             AND x.provider NOT IN ('anidb','season')) AS named,
           EXISTS (SELECT FROM external_ids x WHERE x.item_id=i.id
             AND x.provider='tvdb') AS known
         FROM seasons s JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
         WHERE s.show_id=$1",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    let values: Vec<&str> = listed
        .iter()
        .filter_map(|l| Some(l.target.as_ref()?.value.as_str()))
        .collect();
    let known: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT value,item_id FROM external_ids
         WHERE kind='episode' AND provider='tvdb' AND value=ANY($1)",
    )
    .bind(values)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();

    let places: HashMap<(i32, i32), &Held> =
        held.iter().map(|h| ((h.season, h.number), h)).collect();
    let by_id: HashMap<i32, (i32, i32)> =
        held.iter().map(|h| (h.id, (h.season, h.number))).collect();
    let mut days = HashMap::<i64, Vec<(i32, i32)>>::new();
    let mut titles = HashMap::<String, Vec<(i32, i32)>>::new();
    for held in held.iter().filter(|h| h.named) {
        let title = words(&held.title);
        if !generic(&title) {
            let places = titles.entry(title).or_default();
            places.push((held.season, held.number));
        }
        if let Some(day) = held.date.as_deref().and_then(day) {
            days.entry(day)
                .or_default()
                .push((held.season, held.number));
        }
    }
    // (Season, number), TVDB ID and day of each listed episode.
    let asked = listed.iter().filter_map(|link| {
        let place = (link.placements.first()?.season, link.position?);
        let id = link.target.as_ref()?.value.as_str();
        Some((link, place, id, link.date.as_deref()?))
    });
    let own: HashMap<(i32, i32), (i64, Vec<String>)> = asked
        .clone()
        .filter_map(|(link, place, id, date)| {
            let names = english.get(id).copied().into_iter().chain([&link.title]);
            Some((place, (day(date)?, names.map(|name| words(name)).collect())))
        })
        .collect();
    let own = &own;
    // Places with the same name, where TVDB itself has something else.
    let namesakes = |place: (i32, i32)| {
        let names = own.get(&place).into_iter().flat_map(|own| &own.1);
        names
            .flat_map(|name| {
                titles
                    .get(name)
                    .into_iter()
                    .flatten()
                    .zip(std::iter::repeat(name))
            })
            .filter(move |(other, name)| {
                **other != place && own.get(*other).is_none_or(|own| !own.1.contains(name))
            })
            .map(|(other, _)| *other)
    };
    // How many places of a season have the same day in both, less those that differ.
    let mut alike = HashMap::<i32, i32>::new();
    for held in held.iter().filter(|h| h.named) {
        let there = own.get(&(held.season, held.number));
        if let (Some(own), Some(day)) = (there, held.date.as_deref().and_then(day)) {
            let same = own.0.abs_diff(day) <= 1;
            *alike.entry(held.season).or_default() += if same { 1 } else { -1 };
        }
    }
    // Both must count a season alike. Specials are numbered one by one.
    let apart: HashSet<i32> = asked
        .clone()
        .filter(|(_, place, id, _)| {
            let there = known.get(*id).and_then(|item| by_id.get(item));
            let other = |at: &(i32, i32)| *at != *place;
            place.0 > 0
                && match there {
                    _ if alike.get(&place.0).is_some_and(|sum| *sum < 0) => true,
                    Some(there) => other(there),
                    None => !known.contains_key(*id) && namesakes(*place).any(|at| at.0 > 0),
                }
        })
        .map(|(_, place, _, _)| place.0)
        .collect();
    let (mut free, mut ask) = (Vec::new(), Vec::new());
    for (link, place, id, date) in asked {
        let (Some(&season), Some(aired)) = (seasons.get(&place.0), day(date)) else {
            continue;
        };
        if known.contains_key(id) {
            continue;
        }
        // The same episode under another number, unless TVDB has one of its own
        // there: the two parts of one evening.
        let same_day: Vec<(i32, i32)> = (aired - 1..=aired + 1)
            .flat_map(|day| {
                days.get(&day)
                    .into_iter()
                    .flatten()
                    .map(move |at| (day, *at))
            })
            .filter(|(day, at)| {
                *at != place && own.get(at).is_none_or(|own| own.0.abs_diff(*day) > 1)
            })
            .map(|(_, at)| at)
            .collect();
        let same_name: Vec<(i32, i32)> = namesakes(place).collect();
        if places.get(&place).is_none_or(|held| !held.named) {
            // A special often comes on the day of a regular episode.
            let by_day = same_name.is_empty() && (place.0 > 0 || same_day.len() == 1);
            let there = if by_day { &same_day } else { &same_name };
            let there = there.iter().filter_map(|at| places.get(at));
            ask.extend(there.filter(|held| !held.known).map(|held| held.id));
        }
        // A special without a name says nothing.
        let unnamed = place.0 == 0
            && own
                .get(&place)
                .is_none_or(|own| own.1.iter().all(|name| generic(name)));
        if unnamed || apart.contains(&place.0) || !same_day.is_empty() || !same_name.is_empty() {
            continue;
        }
        let special = match places.get(&place) {
            None => None,
            Some(held) if held.named => continue,
            Some(held) => match held.date.as_deref() {
                Some(other) if other != date && place.0 == 0 => Some(held.id),
                Some(other) if other != date => continue,
                _ => None,
            },
        };
        free.push(Free {
            season,
            link,
            special,
        });
    }
    free.sort_by_key(|f| f.season);
    ask.sort_unstable();
    ask.dedup();
    Ok((free, ask))
}

/// The place keeps its item, which files may stand on. What AniDB said of its
/// special goes to an item of its own.
async fn move_out(tx: &mut Tx<'_>, place: i32) -> Result<()> {
    let held: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "WITH gone AS (DELETE FROM external_ids WHERE item_id=$1 AND provider='anidb'
           RETURNING value)
         SELECT gone.value,i.title,i.date FROM gone JOIN items i ON i.id=$1",
    )
    .bind(place)
    .fetch_all(&mut **tx)
    .await?;
    if let Some((_, title, date)) = held.first() {
        let ids: Vec<(&str, &str)> = held.iter().map(|h| ("anidb", h.0.as_str())).collect();
        let own = items::find_or_create_many(tx, "episode", &[(title.as_str(), &ids)]).await?;
        sqlx::query("UPDATE items SET date=$2 WHERE id=ANY($1)")
            .bind(&own)
            .bind(date)
            .execute(&mut **tx)
            .await?;
        for table in ["titles", "descriptions", "artwork"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET item_id=$2 WHERE item_id=$1 AND provider='anidb'"
            )))
            .bind(place)
            .bind(own[0])
            .execute(&mut **tx)
            .await?;
        }
        items::changed_many(tx, &own).await?;
    }
    sqlx::query(
        "UPDATE items i SET title='Episode '||e.number,date=NULL FROM episodes e
         WHERE i.id=$1 AND e.item_id=i.id",
    )
    .bind(place)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The names in other languages came before the episodes they belong to.
async fn translated(tx: &mut Tx<'_>, pages: &[(String, Facts)]) -> Result<u64> {
    let mut changed = 0;
    for (language, facts) in pages {
        changed += save::translated(tx, language, &facts.links).await?;
    }
    Ok(changed)
}

/// The English names by TVDB ID.
pub(super) fn english(pages: &[(String, Facts)]) -> HashMap<&str, &String> {
    pages
        .iter()
        .filter(|(language, _)| language.starts_with("en"))
        .flat_map(|(_, facts)| &facts.links)
        .filter_map(|link| Some((link.target.as_ref()?.value.as_str(), &link.title)))
        .collect()
}

/// The kept lists of names, each with its language.
pub(super) async fn pages(
    tx: &mut Tx<'_>,
    show: i32,
    series: &str,
) -> Result<Vec<(String, Facts)>> {
    let kept: Vec<(String, String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.section,s.key,t.code,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         JOIN terms t ON t.id=s.language_id
         WHERE s.item_id=$1 AND s.provider='tvdb' AND starts_with(s.key,$2) ORDER BY s.id",
    )
    .bind(show)
    .bind(format!("{series}{}", super::translations::PART))
    .fetch_all(&mut **tx)
    .await?;
    let mut pages = Vec::new();
    for (section, key, language, body) in kept {
        if let Some(facts) = read(&section, &key, &body)? {
            pages.push((language, facts));
        }
    }
    Ok(pages)
}
