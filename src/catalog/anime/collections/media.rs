//! What AniList says about each anime and its relations. It is asked by ID,
//! fifty at a time, and every answer is kept.

use crate::{items, response_body, sources};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const SECTION: &str = "media_relations";
const BATCH: usize = 50;
/// The most requests of one run.
const REQUESTS: usize = 120;
/// The longest wait for the provider's next start before the run gives up.
const PATIENCE: f64 = 90.0;
const LIMIT: usize = 4 << 20;
const QUERY: &str = "query ($ids:[Int]) { Page(perPage:50) { media(id_in:$ids, type:ANIME) { \
    id format status episodes synonyms title { romaji english native } \
    startDate { year month day } endDate { year month day } \
    relations { edges { relationType node { id type format title { romaji english } } } } } } }";

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Title {
    pub romaji: Option<String>,
    pub english: Option<String>,
    pub native: Option<String>,
}

impl Title {
    pub fn shown(&self) -> Option<&str> {
        self.english.as_deref().or(self.romaji.as_deref())
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) struct Date {
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub day: Option<u32>,
}

impl Date {
    /// `YYYY-MM-DD`, when all of it is known.
    pub fn day(self) -> Option<String> {
        Some(format!(
            "{:04}-{:02}-{:02}",
            self.year?, self.month?, self.day?
        ))
    }
    /// Unknown parts sort last.
    pub fn order(self) -> (i32, u32, u32) {
        (
            self.year.unwrap_or(9999),
            self.month.unwrap_or(99),
            self.day.unwrap_or(99),
        )
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Node {
    pub id: i64,
    #[serde(rename = "type")]
    pub medium: Option<String>,
    pub format: Option<String>,
    #[serde(default)]
    pub title: Title,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Edge {
    #[serde(rename = "relationType")]
    pub relation: String,
    pub node: Node,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Edges {
    #[serde(default)]
    pub edges: Vec<Edge>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Media {
    pub id: i64,
    pub format: Option<String>,
    pub status: Option<String>,
    pub episodes: Option<i32>,
    #[serde(default)]
    pub synonyms: Vec<String>,
    #[serde(default)]
    pub title: Title,
    #[serde(default, rename = "startDate")]
    pub start: Date,
    #[serde(default, rename = "endDate")]
    pub end: Date,
    #[serde(default)]
    pub relations: Edges,
}

impl Media {
    pub fn name(&self) -> String {
        self.title
            .shown()
            .map_or_else(|| self.id.to_string(), str::to_owned)
    }
    pub fn is(&self, format: &str) -> bool {
        self.format.as_deref() == Some(format)
    }
    /// The anime it relates to, with how.
    pub fn anime(&self) -> impl Iterator<Item = &Edge> {
        self.relations
            .edges
            .iter()
            .filter(|edge| edge.node.medium.as_deref() == Some("ANIME"))
    }
}

/// The relations that are stored, in the words AniDB uses for them.
fn role(relation: &str) -> Option<&'static str> {
    Some(match relation {
        "SEQUEL" => "related:Sequel",
        "PREQUEL" => "related:Prequel",
        "SIDE_STORY" => "related:Side Story",
        "PARENT" => "related:Parent Story",
        "SUMMARY" => "related:Summary",
        "ALTERNATIVE" => "related:Alternative Version",
        "SPIN_OFF" => "related:Spin-off",
        _ => return None,
    })
}

/// The relations whose other end is read too.
fn followed(relation: &str) -> bool {
    matches!(relation, "SEQUEL" | "PREQUEL" | "SIDE_STORY" | "PARENT")
}

/// The format in the words AniDB uses for it.
fn format(code: &str) -> Option<&'static str> {
    Some(match code {
        "TV" | "TV_SHORT" => "TV Series",
        "MOVIE" => "Movie",
        "OVA" => "OVA",
        "ONA" => "Web",
        "SPECIAL" => "TV Special",
        "MUSIC" => "Music Video",
        _ => return None,
    })
}

/// Say what each anime is and when it began. Only for an entry without a
/// record: the others know it from their own answers, and a series can hold
/// several entries of AniList.
async fn describe(
    tx: &mut sqlx::PgConnection,
    media: &BTreeMap<i64, Media>,
    items: &BTreeMap<i64, i32>,
) -> Result<Vec<i32>> {
    let mut said: BTreeMap<i32, (Option<&str>, Option<String>)> = BTreeMap::new();
    for anime in media.values() {
        for edge in anime.anime() {
            if let Some(item) = items.get(&edge.node.id) {
                said.entry(*item).or_default().0 = edge.node.format.as_deref().and_then(format);
            }
        }
    }
    for anime in media.values() {
        if let Some(item) = items.get(&anime.id) {
            let own = anime.format.as_deref().and_then(format);
            let known = said.entry(*item).or_default();
            *known = (own.or(known.0), anime.start.day());
        }
    }
    let mut terms = BTreeMap::new();
    for name in said.values().filter_map(|s| s.0).collect::<BTreeSet<_>>() {
        terms.insert(name, crate::terms::id(tx, "format", name, name).await?);
    }
    Ok(sqlx::query_scalar(
        "WITH want AS MATERIALIZED (
           SELECT w.* FROM unnest($1::int[],$2::int2[],$3::text[]) w(id,format,date)
           WHERE NOT EXISTS (SELECT FROM sources s WHERE s.item_id=w.id)
         ), formats AS (
           UPDATE shows s SET format_id=w.format FROM want w
           WHERE s.item_id=w.id AND w.format IS NOT NULL AND s.format_id IS DISTINCT FROM w.format
           RETURNING s.item_id
         ), days AS (
           UPDATE items i SET date=w.date FROM want w
           WHERE i.id=w.id AND i.date IS NULL AND w.date IS NOT NULL
           RETURNING i.id
         )
         SELECT item_id FROM formats UNION SELECT id FROM days",
    )
    .bind(said.keys().copied().collect::<Vec<_>>())
    .bind(
        said.values()
            .map(|s| s.0.map(|name| terms[name]))
            .collect::<Vec<_>>(),
    )
    .bind(said.values().map(|s| s.1.clone()).collect::<Vec<_>>())
    .fetch_all(tx)
    .await?)
}

struct Kept {
    media: Option<Media>,
    days: i64,
}

impl Kept {
    /// A finished anime changes rarely, but can get a sequel.
    fn due(&self) -> bool {
        let finished = self
            .media
            .as_ref()
            .is_some_and(|m| m.status.as_deref() == Some("FINISHED"));
        self.days >= if finished { 60 } else { 7 }
    }
}

async fn kept(pool: &PgPool) -> Result<BTreeMap<i64, Kept>> {
    let rows: Vec<(String, Option<Vec<u8>>, i64)> = sqlx::query_as(
        "SELECT s.key,a.body,
           coalesce(extract(epoch FROM now()-s.checked_at),1e9)::int8/86400
         FROM sources s LEFT JOIN answers a ON a.source_id=s.id
         WHERE s.provider='anilist' AND s.section=$1",
    )
    .bind(SECTION)
    .fetch_all(pool)
    .await?;
    let mut all = BTreeMap::new();
    for (key, body, days) in rows {
        let media = body
            .map(|body| sources::unpack(&body))
            .transpose()?
            .and_then(|body| serde_json::from_slice(&body).ok());
        if let Ok(id) = key.parse() {
            all.insert(id, Kept { media, days });
        }
    }
    Ok(all)
}

/// Wait for the provider's turn and take it. False when it is closed for
/// longer than a run waits.
async fn turn(pool: &PgPool) -> Result<bool> {
    loop {
        let taken = sqlx::query(
            "UPDATE providers SET next_start_at=clock_timestamp()+interval_ms*interval '1 millisecond'
             WHERE provider='anilist' AND NOT paused AND next_start_at<=clock_timestamp()
               AND coalesce(blocked_until<=clock_timestamp(),true)",
        )
        .execute(pool)
        .await?
        .rows_affected();
        if taken > 0 {
            return Ok(true);
        }
        let wait: Option<f64> = sqlx::query_scalar(
            "SELECT CASE WHEN paused OR blocked_until='infinity' THEN NULL
               ELSE extract(epoch FROM greatest(next_start_at,coalesce(blocked_until,next_start_at))
                 -clock_timestamp())::float8 END
             FROM providers WHERE provider='anilist'",
        )
        .fetch_optional(pool)
        .await?
        .flatten();
        match wait {
            Some(wait) if wait <= PATIENCE => {
                tokio::time::sleep(Duration::from_secs_f64(wait.max(0.1))).await;
            }
            _ => return Ok(false),
        }
    }
}

/// Keep the provider closed for the time it asks for.
async fn hold(pool: &PgPool, seconds: i64) -> Result<()> {
    sqlx::query(
        "UPDATE providers SET next_start_at=greatest(next_start_at,
           clock_timestamp()+$1*interval '1 second') WHERE provider='anilist'",
    )
    .bind(seconds)
    .execute(pool)
    .await?;
    Ok(())
}

/// One request. `None` when the provider refuses for now.
async fn ask(pool: &PgPool, client: &reqwest::Client, ids: &[i64]) -> Result<Option<Vec<Media>>> {
    let response = client
        .post("https://graphql.anilist.co")
        .header("Content-Type", "application/json")
        .body(serde_json::json!({"query":QUERY,"variables":{"ids":ids}}).to_string())
        .send()
        .await?;
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
    };
    let after = header("retry-after").unwrap_or(60).clamp(1, 3600);
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        hold(pool, after).await?;
        return Ok(None);
    }
    if header("x-ratelimit-remaining") == Some(0) {
        hold(pool, after).await?;
    }
    ensure!(
        response.status().is_success(),
        "AniList answered {}",
        response.status()
    );
    let body = response_body::read(response, LIMIT)
        .await
        .ok()
        .context("AniList answer not read")?;
    #[derive(Deserialize)]
    struct Answer {
        data: Data,
    }
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "Page")]
        page: Page,
    }
    #[derive(Deserialize)]
    struct Page {
        media: Vec<Media>,
    }
    let answer: Answer = serde_json::from_slice(&body).context("unexpected AniList answer")?;
    Ok(Some(answer.data.page.media))
}

/// Keep what was answered, and that the rest is unknown there.
async fn keep(pool: &PgPool, asked: &[i64], found: &[Media]) -> Result<()> {
    let mut tx = pool.begin().await?;
    for &id in asked {
        let source =
            sources::request(&mut tx, None, "anilist", SECTION, &id.to_string(), "und").await?;
        let end = match found.iter().find(|media| media.id == id) {
            Some(media) => {
                sources::answer(&mut tx, source, &serde_json::to_vec(media)?).await?;
                sources::Finish::Ready
            }
            None => sources::Finish::Missing,
        };
        sources::finish(&mut tx, source, end).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The anime of the seeds and everything their chains lead to. The second
/// value is false when some could not be read yet, and the chains are short.
pub(super) async fn read(
    pool: &PgPool,
    seeds: &BTreeSet<i64>,
) -> Result<(BTreeMap<i64, Media>, bool)> {
    let mut kept = kept(pool).await?;
    let client = crate::loopback::guard(reqwest::Client::builder().no_proxy())
        .user_agent(concat!(
            "HeyaMetadata/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/HeyaMedia/HeyaMetadata)"
        ))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let fixtures = std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some();
    let mut requests = 0;
    let complete = loop {
        // Everything reachable from the seeds through what is kept so far.
        let mut seen = seeds.clone();
        let mut queue: Vec<i64> = seeds.iter().copied().collect();
        let (mut due, mut unknown) = (Vec::new(), false);
        while let Some(id) = queue.pop() {
            let row = kept.get(&id);
            if row.is_none() {
                unknown = true;
                due.push(id);
            } else if row.is_some_and(Kept::due) {
                due.push(id);
            }
            for edge in row
                .and_then(|r| r.media.as_ref())
                .into_iter()
                .flat_map(Media::anime)
            {
                if followed(&edge.relation) && seen.insert(edge.node.id) {
                    queue.push(edge.node.id);
                }
            }
        }
        if due.is_empty() {
            break true;
        }
        if fixtures || requests >= REQUESTS || !turn(pool).await? {
            break !unknown;
        }
        requests += 1;
        due.sort_unstable();
        due.truncate(BATCH);
        let found = match ask(pool, &client, &due).await {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!("could not read AniList relations: {error:#}");
                break !unknown;
            }
        };
        keep(pool, &due, &found).await?;
        for &id in &due {
            let media = found.iter().find(|media| media.id == id).cloned();
            kept.insert(id, Kept { media, days: 0 });
        }
    };
    let media = kept
        .into_iter()
        .filter_map(|(id, row)| Some((id, row.media?)))
        .collect();
    Ok((media, complete))
}

/// Put the relations where those of AniDB are. Returns how many anime changed.
pub(super) async fn relate(pool: &PgPool, media: &BTreeMap<i64, Media>) -> Result<i64> {
    let (mut names, mut pairs) = (BTreeMap::new(), Vec::new());
    for anime in media.values() {
        for edge in anime.anime() {
            let Some(kind) = role(&edge.relation) else {
                continue;
            };
            names.insert(anime.id, anime.name());
            names
                .entry(edge.node.id)
                .or_insert_with(|| edge.node.title.shown().unwrap_or("Anime").to_owned());
            pairs.push((anime.id, edge.node.id, kind));
        }
    }
    let ids: Vec<(i64, String, String)> = names
        .into_iter()
        .map(|(id, name)| (id, id.to_string(), name))
        .collect();
    let mut items_by_id = BTreeMap::new();
    for chunk in ids.chunks(1000) {
        let claims: Vec<[(&str, &str); 1]> = chunk
            .iter()
            .map(|(_, id, _)| [("anilist", id.as_str())])
            .collect();
        let wanted: Vec<(&str, &[(&str, &str)])> = chunk
            .iter()
            .zip(&claims)
            .map(|((_, _, name), ids)| (name.as_str(), ids.as_slice()))
            .collect();
        let mut tx = pool.begin().await?;
        let found = items::find_or_create_many(&mut tx, "anime", &wanted).await?;
        tx.commit().await?;
        items_by_id.extend(chunk.iter().map(|row| row.0).zip(found));
    }
    let rows: Vec<(i32, i32, &str)> = pairs
        .iter()
        .filter_map(|(from, to, kind)| {
            Some((*items_by_id.get(from)?, *items_by_id.get(to)?, *kind))
        })
        .filter(|(from, to, _)| from != to)
        .collect();
    let read: Vec<i32> = media
        .keys()
        .filter_map(|id| items_by_id.get(id).copied())
        .collect();
    let mut tx = pool.begin().await?;
    let mut changed: Vec<i32> = sqlx::query_scalar(
        "WITH want AS MATERIALIZED (
           SELECT DISTINCT * FROM unnest($2::int[],$3::int[],$4::text[]) w(item_id,other_id,type)
         ), del AS (
           DELETE FROM relations r WHERE r.item_id=ANY($1) AND r.provider='anilist'
             AND r.type LIKE 'related:%' AND NOT EXISTS (SELECT FROM want w
               WHERE w.item_id=r.item_id AND w.type=r.type AND w.other_id=r.other_id)
           RETURNING item_id
         ), ins AS (
           INSERT INTO relations(item_id,other_id,provider,type)
           SELECT item_id,other_id,'anilist',type FROM want
           ON CONFLICT (item_id,type,other_id,provider) DO NOTHING
           RETURNING item_id
         )
         SELECT item_id FROM del UNION SELECT item_id FROM ins",
    )
    .bind(&read)
    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    changed.extend(describe(&mut tx, media, &items_by_id).await?);
    changed.sort_unstable();
    changed.dedup();
    if !changed.is_empty() {
        items::changed_many(&mut tx, &changed).await?;
    }
    tx.commit().await?;
    Ok(i64::try_from(changed.len())?)
}

#[cfg(test)]
mod tests {
    use super::format;

    #[test]
    fn a_film_and_an_ova_are_told_from_a_series() {
        assert_eq!(format("MOVIE"), Some("Movie"));
        assert_eq!(format("OVA"), Some("OVA"));
        assert_eq!(format("TV_SHORT"), Some("TV Series"));
        assert_eq!(format("MANGA"), None);
    }
}
