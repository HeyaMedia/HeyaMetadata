//! Read what Deezer and Apple say of songs' words from their kept answers. No
//! shop is asked. Without `apply` it only counts.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;

use super::{extras::mark, model::Explicit};

const ANSWERS: i64 = 500;
const ROWS: usize = 5_000;

/// The shop and song ID of one song under each mark.
type Said = BTreeMap<Explicit, (&'static str, String)>;

#[derive(Default)]
struct Read {
    /// By shop and its song ID.
    songs: HashMap<(&'static str, String), Explicit>,
    /// By shop, its release ID and its song ID.
    tracks: HashMap<(&'static str, String, String), Explicit>,
    /// Clean and explicit songs by artist and title, to show some.
    named: BTreeMap<(String, String), Said>,
}

impl Read {
    /// Every row of an answer that says something of a song.
    fn walk(&mut self, shop: &'static str, release: Option<&str>, value: &Value) {
        match value {
            Value::Array(rows) => {
                for row in rows {
                    self.walk(shop, release, row);
                }
            }
            Value::Object(row) => {
                self.row(shop, release, value);
                for part in row.values() {
                    self.walk(shop, release, part);
                }
            }
            _ => {}
        }
    }

    fn row(&mut self, shop: &'static str, release: Option<&str>, row: &Value) {
        let (id, title, artist) = match shop {
            "deezer" => (&row["id"], &row["title"], &row["artist"]["name"]),
            _ => (&row["trackId"], &row["trackName"], &row["artistName"]),
        };
        let (Some(id), Some(mark)) = (id.as_u64(), mark(shop, row)) else {
            return;
        };
        // A Deezer album says this of itself too; its tracks have a length.
        if shop == "deezer" && row["duration"].is_null() || row["record_type"].is_string() {
            return;
        }
        let id = id.to_string();
        let held = self.songs.entry((shop, id.clone())).or_insert(mark);
        *held = (*held).max(mark);
        if let Some(release) = release {
            self.tracks
                .insert((shop, release.to_owned(), id.clone()), mark);
        }
        if mark != Explicit::NotExplicit
            && let (Some(title), Some(artist)) = (title.as_str(), artist.as_str())
        {
            self.named
                .entry((artist.to_lowercase(), title.to_lowercase()))
                .or_default()
                .insert(mark, (shop, id));
        }
    }
}

async fn read(pool: &PgPool) -> Result<Read> {
    let mut read = Read::default();
    let (mut after, mut answers, mut broken) = (0i32, 0u64, 0u64);
    loop {
        let rows: Vec<(i32, String, String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT s.id,s.provider,s.section,s.key,a.body
             FROM sources s JOIN answers a ON a.source_id=s.id
             WHERE s.id>$1 AND s.provider IN ('deezer','apple')
               AND s.section IN ('recording','release','search_recording','search_release','artist')
             ORDER BY s.id LIMIT $2",
        )
        .bind(after)
        .bind(ANSWERS)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last().map(|row| row.0) else {
            break;
        };
        after = last;
        for (_, provider, section, key, body) in rows {
            answers += 1;
            let Some(body) = crate::sources::unpack(&body)
                .ok()
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            else {
                broken += 1;
                continue;
            };
            let shop = if provider == "deezer" {
                "deezer"
            } else {
                "apple"
            };
            let release =
                (section == "release").then(|| key.split('/').next().unwrap_or(&key).to_owned());
            read.walk(shop, release.as_deref(), &body);
        }
        if answers % 10_000 < ANSWERS as u64 {
            println!("{answers} answers read, through source {after}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("{answers} answers read, {broken} broken");
    Ok(read)
}

/// The songs that the shop IDs lead to, and what would be or was written.
async fn songs(pool: &PgPool, read: &Read, apply: bool) -> Result<()> {
    // A record can have IDs of both shops, so the greatest is chosen per record.
    let mut records: HashMap<i32, Explicit> = HashMap::new();
    let mut found = BTreeMap::<(&str, Explicit), (u64, u64)>::new();
    for shop in ["deezer", "apple"] {
        let ids: Vec<(&String, Explicit)> = read
            .songs
            .iter()
            .filter(|((of, _), _)| *of == shop)
            .map(|((_, id), mark)| (id, *mark))
            .collect();
        for part in ids.chunks(ROWS) {
            let marks: HashMap<&str, Explicit> =
                part.iter().map(|(id, mark)| (id.as_str(), *mark)).collect();
            for mark in marks.values() {
                found.entry((shop, *mark)).or_default().0 += 1;
            }
            let rows: Vec<(i32, String)> = sqlx::query_as(
                "SELECT x.item_id,x.value FROM external_ids x
                 WHERE x.kind='song' AND x.provider=$1 AND x.value=ANY($2)",
            )
            .bind(shop)
            .bind(part.iter().map(|row| row.0.as_str()).collect::<Vec<_>>())
            .fetch_all(pool)
            .await?;
            for (item, id) in rows {
                let Some(mark) = marks.get(id.as_str()).copied() else {
                    continue;
                };
                found.entry((shop, mark)).or_default().1 += 1;
                let held = records.entry(item).or_insert(mark);
                *held = (*held).max(mark);
            }
        }
    }
    for ((shop, mark), (ids, items)) in &found {
        println!(
            "{shop} {}: {ids} song IDs, {items} of them a record",
            mark.name()
        );
    }
    let mut total = BTreeMap::<Explicit, u64>::new();
    for mark in records.values() {
        *total.entry(*mark).or_default() += 1;
    }
    for (mark, count) in &total {
        println!("song records marked {}: {count}", mark.name());
    }
    if !apply {
        return Ok(());
    }
    let records: Vec<(i32, &str)> = records
        .into_iter()
        .map(|(item, mark)| (item, mark.name()))
        .collect();
    let mut written = 0;
    for part in records.chunks(ROWS) {
        let (items, marks): (Vec<i32>, Vec<&str>) = part.iter().copied().unzip();
        written += sqlx::query(
            "UPDATE songs s SET explicit=greatest(s.explicit,w.mark::explicit_mark)
             FROM unnest($1::int[],$2::text[]) w(id,mark)
             WHERE s.item_id=w.id
               AND s.explicit IS DISTINCT FROM greatest(s.explicit,w.mark::explicit_mark)",
        )
        .bind(items)
        .bind(marks)
        .execute(pool)
        .await?
        .rows_affected();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("{written} songs written");
    Ok(())
}

/// The tracks of shop releases, as their own lists say.
async fn tracks(pool: &PgPool, read: &Read, apply: bool) -> Result<()> {
    let count = "SELECT count(*) FROM unnest($1::text[],$2::text[]) w(release,song)
         JOIN external_ids a ON a.kind='release' AND a.provider=$3 AND a.value=w.release
         JOIN external_ids b ON b.kind='song' AND b.provider=$3 AND b.value=w.song
         JOIN relations r ON r.item_id=a.item_id AND r.other_id=b.item_id AND r.type='store_track'";
    let write = "UPDATE relations r SET explicit=w.mark::explicit_mark
         FROM unnest($1::text[],$2::text[],$4::text[]) w(release,song,mark)
         JOIN external_ids a ON a.kind='release' AND a.provider=$3 AND a.value=w.release
         JOIN external_ids b ON b.kind='song' AND b.provider=$3 AND b.value=w.song
         WHERE r.item_id=a.item_id AND r.other_id=b.item_id AND r.type='store_track'
           AND r.explicit IS DISTINCT FROM w.mark::explicit_mark";
    for shop in ["deezer", "apple"] {
        let rows: Vec<(&str, &str, &str)> = read
            .tracks
            .iter()
            .filter(|((of, ..), _)| *of == shop)
            .map(|((_, release, song), mark)| (release.as_str(), song.as_str(), mark.name()))
            .collect();
        let (mut links, mut written) = (0i64, 0u64);
        for part in rows.chunks(ROWS) {
            let releases: Vec<&str> = part.iter().map(|row| row.0).collect();
            let songs: Vec<&str> = part.iter().map(|row| row.1).collect();
            links += sqlx::query_scalar::<_, i64>(count)
                .bind(&releases)
                .bind(&songs)
                .bind(shop)
                .fetch_one(pool)
                .await?;
            if apply {
                written += sqlx::query(write)
                    .bind(&releases)
                    .bind(&songs)
                    .bind(shop)
                    .bind(part.iter().map(|row| row.2).collect::<Vec<_>>())
                    .execute(pool)
                    .await?
                    .rows_affected();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        println!(
            "{shop} release tracks: {} listed, {links} of them kept, {written} written",
            rows.len()
        );
    }
    Ok(())
}

fn examples(read: &Read) {
    let line = |(artist, title): &(String, String), said: &Said| {
        let said: Vec<String> = said
            .iter()
            .map(|(mark, (shop, id))| format!("{} ({shop} {id})", mark.name()))
            .collect();
        println!("  {artist} — {title}: {}", said.join(", "));
    };
    println!("Clean versions of explicit songs:");
    for (name, said) in read
        .named
        .iter()
        .filter(|(_, said)| said.len() > 1)
        .step_by(7)
        .take(12)
    {
        line(name, said);
    }
    println!("Other marked songs:");
    for (name, said) in read
        .named
        .iter()
        .filter(|(_, said)| said.len() == 1)
        .step_by(997)
        .take(8)
    {
        line(name, said);
    }
}

pub(crate) async fn marks(pool: &PgPool, apply: bool) -> Result<()> {
    let read = read(pool).await?;
    examples(&read);
    songs(pool, &read, apply).await?;
    tracks(pool, &read, apply).await?;
    if !apply {
        println!("Nothing written. Run with --apply to write.");
    }
    Ok(())
}
