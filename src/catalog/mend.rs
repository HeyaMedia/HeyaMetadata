//! Apply the rules for missing numbers again to what is stored, from the kept
//! answers. No provider is asked. Without a file it changes nothing and says
//! what would change. The file holds every row as it was and as it is, one line
//! for each show, and puts them back.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};

use super::{Tx, aired, model::Link, other_names, save};
use crate::{items, sources};

/// What to mend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Part {
    /// TVDB IDs of episodes that a run of days proves.
    Episodes,
    /// AniDB IDs of the seasons, episodes and long series of an anime.
    Seasons,
    /// Which shows that only a list names are anime.
    Marks,
    /// Tell servers of the artists whose Latin name is the one to sort by.
    Names,
}

/// The tables that hold a show and its parts, each after those it points to.
const SHOW: &[(&str, &str)] = &[
    ("items", "id"),
    ("shows", "item_id"),
    ("seasons", "item_id"),
    ("episodes", "item_id"),
    ("external_ids", "item_id"),
    ("episode_numbers", "episode_id"),
    ("titles", "item_id"),
    ("descriptions", "item_id"),
];

/// By table, rows as text. The time of the last change says nothing.
type Rows = BTreeMap<String, BTreeSet<String>>;

/// The rows of these items. `merged` names items that can become one of the
/// others, so every table counts for them and for the show.
async fn rows(tx: &mut Tx<'_>, show: i32, parts: &[i32], merged: &[i32]) -> Result<Rows> {
    let mut wanted: Vec<(&str, &str, Vec<i32>)> = SHOW
        .iter()
        .map(|(table, column)| (*table, *column, parts.to_vec()))
        .collect();
    if !merged.is_empty() {
        let ids: Vec<i32> = merged.iter().copied().chain([show]).collect();
        wanted.push(("items", "id", ids.clone()));
        wanted.extend(items::columns().map(|(table, column)| (table, column, ids.clone())));
    }
    let mut found = Rows::new();
    for (table, column, ids) in wanted {
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT (to_jsonb(t)-'changed_at')::text FROM {table} t WHERE t.{column}=ANY($1)"
        )))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        found.entry(table.to_owned()).or_default().extend(rows);
    }
    Ok(found)
}

/// What one show lost and got, by table.
#[derive(Default, Serialize, Deserialize)]
struct Change {
    show: i32,
    was: BTreeMap<String, Vec<Value>>,
    now: BTreeMap<String, Vec<Value>>,
    /// The public IDs that lead to the show since.
    merged: Vec<(uuid::Uuid, uuid::Uuid)>,
}

impl Change {
    fn between(show: i32, before: &Rows, after: &Rows) -> Result<Self> {
        let only = |left: &Rows, right: &Rows| -> Result<BTreeMap<String, Vec<Value>>> {
            let none = BTreeSet::new();
            let mut found = BTreeMap::new();
            for (table, rows) in left {
                let other = right.get(table).unwrap_or(&none);
                let rows: Vec<Value> = rows
                    .difference(other)
                    .map(|row| serde_json::from_str(row))
                    .collect::<Result<_, _>>()?;
                if !rows.is_empty() {
                    found.insert(table.clone(), rows);
                }
            }
            Ok(found)
        };
        Ok(Self {
            show,
            was: only(before, after)?,
            now: only(after, before)?,
            merged: Vec::new(),
        })
    }

    fn is_empty(&self) -> bool {
        self.was.is_empty() && self.now.is_empty()
    }

    /// Where an ID stood before.
    fn owner(&self, kind: &str, provider: &str, value: &str) -> Option<i32> {
        let mut rows = self.was.get("external_ids").into_iter().flatten();
        let row = rows.find(|row| {
            row["kind"] == kind && row["provider"] == provider && row["value"] == value
        })?;
        i32::try_from(row["item_id"].as_i64()?).ok()
    }

    /// The ID of this provider that an item had and has no more.
    fn had(&self, item: i32, provider: &str) -> Option<&str> {
        let mut rows = self.was.get("external_ids").into_iter().flatten();
        let row = rows.find(|row| row["item_id"] == item && row["provider"] == provider)?;
        row["value"].as_str()
    }

    /// An item that can be gone since.
    async fn said(&self, tx: &mut Tx<'_>, item: i32) -> Result<String> {
        let mut was = self.was.get("items").into_iter().flatten();
        match was.find(|row| row["id"] == item) {
            Some(row) => Ok(format!(
                "at the bare entry “{}”",
                row["title"].as_str().unwrap_or_default()
            )),
            None => Ok(format!("at {}", said(tx, item).await?)),
        }
    }

    /// The IDs of others that an item got.
    fn ids(&self) -> impl Iterator<Item = (i32, &str, &str, &str)> {
        let rows = self.now.get("external_ids").into_iter().flatten();
        rows.filter_map(|row| {
            let id = i32::try_from(row["item_id"].as_i64()?).ok()?;
            let text = |name: &str| row[name].as_str();
            Some((id, text("kind")?, text("provider")?, text("value")?))
        })
    }
}

/// The shows that a part can mend.
async fn shows(pool: &PgPool, part: Part, limit: i64) -> Result<Vec<i32>> {
    let sql = match part {
        Part::Episodes => concat!(
            "SELECT DISTINCT q.item_id FROM sources q
             WHERE q.provider='tvdb' AND q.section IN ('tv','anime') AND q.key !~ '/' AND ",
            sources::has_answer!("q"),
            " AND EXISTS (SELECT FROM seasons s JOIN episodes e ON e.season_id=s.item_id
                WHERE s.show_id=q.item_id AND s.number>0 AND NOT EXISTS (SELECT FROM external_ids x
                  WHERE x.item_id=e.item_id AND x.provider='tvdb'))
             ORDER BY q.item_id LIMIT $1"
        ),
        _ => concat!(
            "SELECT DISTINCT q.item_id FROM sources q JOIN shows s ON s.item_id=q.item_id
             WHERE q.provider='anime_lists' AND s.anime AND ",
            sources::has_answer!("q"),
            " ORDER BY q.item_id LIMIT $1"
        ),
    };
    Ok(sqlx::query_scalar(sql).bind(limit).fetch_all(pool).await?)
}

/// How many are without a number: aired regular episodes, and seasons.
async fn open(tx: &mut Tx<'_>, show: i32) -> Result<[i64; 2]> {
    let (episodes, seasons) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM seasons s JOIN episodes e ON e.season_id=s.item_id
             JOIN items i ON i.id=e.item_id
             WHERE s.show_id=$1 AND s.number>0 AND i.date<=current_date::text
               AND NOT EXISTS (SELECT FROM external_ids x
                 WHERE x.item_id=e.item_id AND x.provider='tvdb')),
           (SELECT count(*) FROM seasons s WHERE s.show_id=$1 AND s.number<>0
               AND NOT EXISTS (SELECT FROM external_ids x WHERE x.provider='anidb'
                 AND x.item_id IN (s.item_id,s.show_id)))",
    )
    .bind(show)
    .fetch_one(&mut **tx)
    .await?;
    Ok([episodes, seasons])
}

/// The show, its seasons and episodes.
async fn parts(tx: &mut Tx<'_>, show: i32) -> Result<Vec<i32>> {
    Ok(sqlx::query_scalar(
        "SELECT $1 UNION SELECT item_id FROM seasons WHERE show_id=$1
         UNION SELECT e.item_id FROM episodes e JOIN seasons s ON s.item_id=e.season_id
           WHERE s.show_id=$1",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?)
}

/// Items that the lists of AniDB or AniList made, and that can be this show.
async fn mentions(tx: &mut Tx<'_>, show: i32) -> Result<Vec<i32>> {
    let Some((_, lists)) = super::anime_sources::saved(tx, show).await? else {
        return Ok(Vec::new());
    };
    let ids = lists.links.iter().flat_map(|link| &link.external_ids);
    let (providers, values): (Vec<&String>, Vec<&String>) = ids.unzip();
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT x.item_id FROM unnest($2::text[],$3::text[]) w(p,v)
         JOIN external_ids x ON x.kind='show' AND x.provider=w.p AND x.value=w.v
         WHERE x.item_id<>$1",
    )
    .bind(show)
    .bind(providers)
    .bind(values)
    .fetch_all(&mut **tx)
    .await?)
}

/// What an item is, to judge a change by: show, place, day and title.
async fn said(tx: &mut Tx<'_>, item: i32) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT concat_ws(' ',w.title,'S'||s.number||coalesce('E'||e.number,''),
             CASE WHEN i.kind<>'show' THEN concat_ws(' ',i.date,'\u{201c}'||i.title||'\u{201d}') END)
         FROM items i LEFT JOIN episodes e ON e.item_id=i.id
         LEFT JOIN seasons s ON s.item_id=coalesce(e.season_id,i.id)
         LEFT JOIN items w ON w.id=coalesce(s.show_id,i.id) WHERE i.id=$1",
    )
    .bind(item)
    .fetch_one(&mut **tx)
    .await?)
}

/// Some of many, picked by chance.
fn some(mut lines: Vec<String>, most: usize) -> Vec<String> {
    lines.sort_by_cached_key(|_| uuid::Uuid::new_v4());
    lines.truncate(most);
    lines
}

/// The longest time that rows were locked.
#[derive(Default)]
struct Locks {
    longest: Duration,
    all: Duration,
}

impl Locks {
    fn add(&mut self, since: Instant) {
        let taken = since.elapsed();
        self.longest = self.longest.max(taken);
        self.all += taken;
    }

    fn say(&self) {
        println!(
            "rows locked for {} ms at most in one transaction, {} ms in all",
            self.longest.as_millis(),
            self.all.as_millis()
        );
    }
}

/// Without `apply`, nothing is written.
pub(crate) async fn mend(
    pool: &PgPool,
    part: Part,
    apply: Option<&Path>,
    limit: Option<u32>,
    examples: usize,
) -> Result<()> {
    let mut file = match apply {
        Some(path) => Some(
            std::fs::File::create_new(path)
                .with_context(|| format!("create {}", path.display()))?,
        ),
        None => None,
    };
    let limit = limit.map_or(i64::MAX, i64::from);
    let shown = match part {
        Part::Names => names(pool, file.as_mut(), limit).await?,
        Part::Marks => marks(pool, file.as_mut(), limit).await?,
        _ => numbers(pool, part, file.as_mut(), limit).await?,
    };
    for line in some(shown, examples) {
        println!("  {line}");
    }
    match apply {
        Some(path) => println!("Written. What stood is in {}", path.display()),
        None => println!("Nothing was written."),
    }
    Ok(())
}

async fn numbers(
    pool: &PgPool,
    part: Part,
    mut file: Option<&mut std::fs::File>,
    limit: i64,
) -> Result<Vec<String>> {
    let shows = shows(pool, part, limit).await?;
    let (mut before, mut after) = ([0; 2], [0; 2]);
    let (mut changed, mut failed, mut merged) = (0u32, 0u32, 0usize);
    let mut got = BTreeMap::<(String, String), u64>::new();
    let mut lost = BTreeMap::<String, usize>::new();
    let mut shown = Vec::new();
    let (mut locks, mut other) = (Locks::default(), 0);
    for &show in &shows {
        let mut tx = pool.begin().await?;
        let count = open(&mut tx, show).await?;
        let own = parts(&mut tx, show).await?;
        let others = match part {
            Part::Seasons => mentions(&mut tx, show).await?,
            _ => Vec::new(),
        };
        let stood = rows(&mut tx, show, &own, &others).await?;
        let since = Instant::now();
        let listed = match part {
            Part::Episodes => aired::pair(&mut tx, show).await,
            _ => save::renumber(&mut tx, show).await,
        };
        let listed = match listed {
            Ok(listed) => listed,
            Err(error) => {
                failed += 1;
                println!("show {show}: {error:#}");
                continue;
            }
        };
        let own: BTreeSet<i32> = own.into_iter().chain(parts(&mut tx, show).await?).collect();
        let own: Vec<i32> = own.into_iter().collect();
        let stands = rows(&mut tx, show, &own, &others).await?;
        let mut change = Change::between(show, &stood, &stands)?;
        let count_after = open(&mut tx, show).await?;
        for at in 0..2 {
            before[at] += count[at];
            after[at] += count_after[at];
        }
        if change.is_empty() {
            tx.rollback().await?;
            locks.add(since);
            continue;
        }
        changed += 1;
        for (table, rows) in &change.was {
            *lost.entry(table.clone()).or_default() += rows.len();
        }
        for (item, kind, provider, value) in change.ids() {
            *got.entry((kind.to_owned(), provider.to_owned()))
                .or_default() += 1;
            if matches!(provider, "tvdb" | "anidb") {
                let key = match (kind, provider) {
                    ("episode", "anidb") => format!("episode {value}"),
                    _ => value.to_owned(),
                };
                let proof = listed.get(&key).map_or("no proof kept", String::as_str);
                let mut before = match change.had(item, provider) {
                    Some(had) => {
                        other += 1;
                        format!("{provider} {had}")
                    }
                    None => "none".to_owned(),
                };
                if let Some(owner) = change.owner(kind, provider, value) {
                    before += &format!(", the ID stood {}", change.said(&mut tx, owner).await?);
                }
                let item = said(&mut tx, item).await?;
                shown.push(format!(
                    "{item}: {provider} {value}; before: {before}; proof: {proof}"
                ));
            }
        }
        let gone: Vec<uuid::Uuid> = change
            .was
            .get("items")
            .into_iter()
            .flatten()
            .filter_map(|row| row["uuid"].as_str()?.parse().ok())
            .collect();
        change.merged =
            sqlx::query_as("SELECT old_uuid,new_uuid FROM item_merges WHERE old_uuid=ANY($1)")
                .bind(gone)
                .fetch_all(&mut *tx)
                .await?;
        merged += change.merged.len();
        if let Some(file) = &mut file {
            writeln!(file, "{}", serde_json::to_string(&change)?)?;
            // What stood is on disk before the change is kept.
            file.sync_all()?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        locks.add(since);
    }
    locks.say();
    println!(
        "{} shows looked at, {changed} change, {failed} failed",
        shows.len()
    );
    let what = match part {
        Part::Episodes => ("aired regular episodes without a TVDB ID", 0),
        _ => ("seasons without an AniDB ID of their own or of the show", 1),
    };
    println!(
        "{}: {} before, {} after",
        what.0, before[what.1], after[what.1]
    );
    for ((kind, provider), count) in &got {
        println!("{kind}: {count} {provider} IDs given");
    }
    println!("{other} of these had another ID before");
    for (table, count) in &lost {
        println!("{table}: {count} rows taken away or changed");
    }
    println!("{merged} bare entries become the show that they are, with a redirect");
    Ok(shown)
}

/// Read what the kept answers of TMDB say of the shows in their lists.
async fn marks(pool: &PgPool, file: Option<&mut std::fs::File>, limit: i64) -> Result<Vec<String>> {
    let (mut after, mut read) = (0, 0u64);
    let mut kinds = BTreeMap::<String, Link>::new();
    loop {
        let rows: Vec<(i32, String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT q.id,q.section,q.key,a.body FROM sources q JOIN answers a ON a.source_id=q.id
             WHERE q.id>$1 AND q.provider='tmdb' AND q.section IN ('tv','anime') AND q.key !~ '/'
             ORDER BY q.id LIMIT 200",
        )
        .bind(after)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last() else { break };
        after = last.0;
        for (_, section, key, body) in rows {
            let key = crate::movies::SourceKey::new("tmdb", &section, &key, "und");
            let Ok(body) = sources::unpack(&body) else {
                continue;
            };
            read += 1;
            if let crate::movies::Outcome::Found(payload) = crate::movies::answered(&body, &key) {
                for link in payload.facts.links {
                    if matches!(link.relation.as_str(), "similar" | "recommendation")
                        && let Some(target) = &link.target
                    {
                        kinds.insert(target.value.clone(), link);
                    }
                }
            }
        }
    }
    let mut tx = pool.begin().await?;
    let found: Vec<(String, i32)> = sqlx::query_as(
        "SELECT x.value,x.item_id FROM external_ids x
         WHERE x.kind='show' AND x.provider='tmdb' AND x.value=ANY($1)",
    )
    .bind(kinds.keys().collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    let found: Vec<(&Link, i32)> = found
        .iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|(value, id)| (&kinds[value], *id))
        .collect();
    let ids: Vec<i32> = found.iter().map(|f| f.1).collect();
    let marked =
        "SELECT s.item_id,s.anime,i.title,i.date FROM shows s JOIN items i ON i.id=s.item_id
         WHERE s.item_id=ANY($1) ORDER BY md5(i.uuid::text)";
    type Marked = (i32, bool, String, Option<String>);
    let stood: Vec<Marked> = sqlx::query_as(marked)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    let since = Instant::now();
    let mut locks = Locks::default();
    save::mark_shows(&mut tx, &found).await?;
    let stands: Vec<Marked> = sqlx::query_as(marked)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    let (bare,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM shows s WHERE s.anime
           AND NOT EXISTS (SELECT FROM sources q WHERE q.item_id=s.item_id)
           AND NOT EXISTS (SELECT FROM external_ids x
             WHERE x.item_id=s.item_id AND x.provider IN ('anidb','anilist'))",
    )
    .fetch_one(pool)
    .await?;
    let mut changed: Vec<&Marked> = Vec::new();
    for (was, is) in stood.iter().zip(&stands) {
        if was.1 != is.1 {
            changed.push(was);
        }
    }
    let gone = changed.iter().filter(|was| was.1).count();
    println!(
        "{read} answers read, {} shows named in their lists",
        found.len()
    );
    println!("{bare} shows are marked as anime by a list alone");
    println!(
        "{gone} of them lose the mark, {} others get it",
        changed.len() - gone
    );
    if let Some(file) = file {
        for was in &changed {
            let row = |anime: bool| {
                let row = serde_json::json!({"item_id": was.0, "anime": anime});
                BTreeMap::from([("marks".to_owned(), vec![row])])
            };
            let change = Change {
                show: was.0,
                was: row(was.1),
                now: row(!was.1),
                ..Change::default()
            };
            writeln!(file, "{}", serde_json::to_string(&change)?)?;
        }
        file.sync_all()?;
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    locks.add(since);
    locks.say();
    Ok(changed
        .iter()
        .map(|(_, was, title, date)| {
            let date = date.as_deref().unwrap_or("no date");
            let (was, is, says) = match was {
                true => ("anime", "no anime", "no Asian animation"),
                false => ("no anime", "anime", "Japanese, Chinese or Korean animation"),
            };
            format!("{title} ({date}): {is}; before: {was}; proof: a list of TMDB calls it {says}")
        })
        .collect())
}

/// Servers ask for the names of an artist again when its record changes.
async fn names(pool: &PgPool, file: Option<&mut std::fs::File>, limit: i64) -> Result<Vec<String>> {
    let artists: Vec<i32> = sqlx::query_scalar(
        "SELECT i.id FROM items i WHERE i.kind='artist' AND i.title ~ '[^\\x01-\\u024f]'
           AND i.id IN (SELECT item_id FROM sources) ORDER BY i.id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut found = Vec::new();
    for some in artists.chunks(200) {
        found.extend(other_names::by_sort_name(pool, some).await?);
    }
    println!(
        "{} artists that somebody opened can have a title in another script; {} get their only Latin name from the one to sort by",
        artists.len(),
        found.len()
    );
    if let Some(file) = file {
        let mut locks = Locks::default();
        for some in found.chunks(500) {
            let mut tx = pool.begin().await?;
            let since = Instant::now();
            let ids: Vec<i32> = some.iter().map(|one| one.0).collect();
            items::changed_many(&mut tx, &ids).await?;
            tx.commit().await?;
            locks.add(since);
        }
        locks.say();
        writeln!(file, "{}", serde_json::to_string(&Change::default())?)?;
    }
    let shown = found.into_iter();
    Ok(shown
        .map(|(_, title, name)| {
            format!("{title}: {name}; before: none; proof: the sort name at MusicBrainz")
        })
        .collect())
}

/// The columns of a table's key, and the others.
async fn columns(tx: &mut Tx<'_>, table: &str) -> Result<(Vec<String>, Vec<String>)> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT a.attname,EXISTS (SELECT FROM pg_index x WHERE x.indrelid=a.attrelid
             AND x.indisprimary AND a.attnum=ANY(x.indkey))
         FROM pg_attribute a WHERE a.attrelid=$1::regclass AND a.attnum>0 AND NOT a.attisdropped
         ORDER BY a.attnum",
    )
    .bind(table)
    .fetch_all(&mut **tx)
    .await?;
    let (key, others): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.1);
    ensure!(!key.is_empty(), "{table} has no key");
    let names = |rows: Vec<(String, bool)>| rows.into_iter().map(|row| row.0).collect();
    Ok((names(key), names(others)))
}

/// Put back what the lines of such a file changed, the last one first.
pub(crate) async fn put_back(pool: &PgPool, file: &Path) -> Result<()> {
    let lines = std::fs::read_to_string(file)?;
    let (mut shows, mut later) = (0, 0);
    for line in lines.lines().rev() {
        let change: Change = serde_json::from_str(line)?;
        if change.is_empty() {
            continue;
        }
        let mut tx = pool.begin().await?;
        later += back(&mut tx, &change).await?;
        items::changed_many(&mut tx, &[change.show]).await?;
        tx.commit().await?;
        shows += 1;
    }
    println!("{shows} shows are as they were; {later} rows changed since and stay");
    Ok(())
}

/// The number of rows that something else changed since.
async fn back(tx: &mut Tx<'_>, change: &Change) -> Result<u64> {
    if let (Some(was), Some(now)) = (change.was.get("marks"), change.now.get("marks")) {
        let done = sqlx::query("UPDATE shows SET anime=$2 WHERE item_id=$1 AND anime=$3")
            .bind(change.show)
            .bind(was[0]["anime"].as_bool())
            .bind(now[0]["anime"].as_bool())
            .execute(&mut **tx)
            .await?;
        return Ok(1 - done.rows_affected());
    }
    let order = |table: &str| {
        let place = SHOW.iter().position(|(name, _)| *name == table);
        (place.unwrap_or(SHOW.len()), table.to_owned())
    };
    let sorted = |rows: &BTreeMap<String, Vec<Value>>| {
        let mut tables: Vec<String> = rows.keys().cloned().collect();
        tables.sort_by_key(|table| order(table));
        tables
    };
    let mut later = 0;
    for table in sorted(&change.now).iter().rev() {
        let (key, _) = columns(tx, table).await?;
        let same = |left: &Value, right: &Value| key.iter().all(|k| left[k] == right[k]);
        let on = key
            .iter()
            .map(|k| format!("t.{k}=r.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        for row in &change.now[table] {
            // One that stood there with other values is written over below.
            if change
                .was
                .get(table)
                .is_some_and(|was| was.iter().any(|old| same(old, row)))
            {
                continue;
            }
            let gone = sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM {table} t USING jsonb_populate_record(NULL::{table},$1) r
                 WHERE {on} AND to_jsonb(t)-'changed_at'=$1"
            )))
            .bind(row)
            .execute(&mut **tx)
            .await?;
            later += 1 - gone.rows_affected().min(1);
        }
    }
    let old: Vec<uuid::Uuid> = change.merged.iter().map(|m| m.0).collect();
    sqlx::query("DELETE FROM item_merges WHERE old_uuid=ANY($1)")
        .bind(old)
        .execute(&mut **tx)
        .await?;
    // An item comes before the picture and the text that it shows.
    let now: String = sqlx::query_scalar("SELECT to_jsonb(now())#>>'{}'")
        .fetch_one(&mut **tx)
        .await?;
    let mut tables: Vec<(bool, String)> = sorted(&change.was)
        .into_iter()
        .map(|table| (false, table))
        .collect();
    if change.was.contains_key("items") {
        tables.push((true, "items".to_owned()));
    }
    let mut kept = BTreeSet::new();
    for (shown, table) in &tables {
        let (shown, (key, others)) = (*shown, columns(tx, table).await?);
        let others: Vec<&String> = others.iter().filter(|name| *name != "changed_at").collect();
        let set = match others.is_empty() {
            true => "NOTHING".to_owned(),
            false => format!(
                "UPDATE SET {}",
                others
                    .iter()
                    .map(|c| format!("{c}=excluded.{c}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        };
        let on = key
            .iter()
            .map(|k| format!("t.{k}=r.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        for row in &change.was[table] {
            let id = key.iter().map(|k| row[k].to_string()).collect::<Vec<_>>();
            let place = (table.clone(), id);
            if !shown {
                // What stands there has to be what the change left, or nothing.
                let mut left = change.now.get(table).into_iter().flatten();
                let left = left.find(|now| key.iter().all(|k| now[k] == row[k]));
                let stands: Option<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT to_jsonb(t)-'changed_at' FROM {table} t,
                     jsonb_populate_record(NULL::{table},$1) r WHERE {on}"
                )))
                .bind(row)
                .fetch_optional(&mut **tx)
                .await?;
                if stands.is_some() && stands.as_ref() != left {
                    later += 1;
                    kept.insert(place.clone());
                }
            }
            if kept.contains(&place) {
                continue;
            }
            let mut row = row.clone();
            if table == "items" {
                row["changed_at"] = now.clone().into();
                if !shown {
                    row["overview_id"] = Value::Null;
                    row["image_id"] = Value::Null;
                }
            }
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {table} OVERRIDING SYSTEM VALUE
                 SELECT * FROM jsonb_populate_record(NULL::{table},$1)
                 ON CONFLICT ({}) DO {set}",
                key.join(",")
            )))
            .bind(row)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(later)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_are_some_of_the_list() {
        let lines: Vec<String> = (0..25).map(|n| n.to_string()).collect();
        let few: BTreeSet<String> = some(lines.clone(), 5).into_iter().collect();
        assert_eq!(few.len(), 5);
        assert!(few.iter().all(|line| lines.contains(line)));
        assert_eq!(some(lines[..3].to_vec(), 5).len(), 3);
        assert!(some(Vec::new(), 5).is_empty());
    }
}
