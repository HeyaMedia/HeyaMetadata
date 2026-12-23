//! Copy the published MusicBrainz rows from ClickHouse into the `mb` tables.
//!
//! One query runs at a time, for one page of rows in key order. Each page is
//! written with COPY and committed together with the place to continue from,
//! so memory stays bounded and a rerun carries on. References are turned into
//! record numbers with one statement per page. Relationships are first staged
//! and then paired, so that the two ends become one row.
use super::{
    columnar::ids,
    direct::Manifest,
    pg::{KINDS, family, kind_id},
    store,
};
use crate::archive::{ClickHouse, transient};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinHandle;
use uuid::Uuid;

const SCHEMA: &str = include_str!("../../migrations/0010_musicbrainz.sql");
const INDEXES: &str = include_str!("indexes.sql");
/// What reads need beyond the schema. A restart drops it with the schema.
const READS: &str = include_str!("../../migrations/0012_musicbrainz_reads.sql");
/// Referenced kinds come before the kinds that refer to them.
const ORDER: [&str; 11] = [
    "area",
    "artist",
    "label",
    "place",
    "event",
    "instrument",
    "series",
    "work",
    "recording",
    "release-group",
    "release",
];
const SETTINGS: &str = "max_threads=2,max_memory_usage=2000000000,max_block_size=8192,\
                        output_format_json_quote_64bit_integers=0";

type Texts = Vec<String>;

// ---- COPY ---------------------------------------------------------------

trait Field {
    /// The text form, or nothing for NULL.
    fn text(&self) -> Option<String>;
}
macro_rules! plain {
    ($($t:ty),*) => {$(impl Field for $t {
        fn text(&self) -> Option<String> {
            Some(self.to_string())
        }
    })*};
}
plain!(i16, i32, f32, f64, bool, Uuid, String, str);
impl<T: Field + ?Sized> Field for &T {
    fn text(&self) -> Option<String> {
        (**self).text()
    }
}
impl<T: Field> Field for Option<T> {
    fn text(&self) -> Option<String> {
        self.as_ref().and_then(Field::text)
    }
}
/// An empty list is NULL.
impl<T: Field> Field for Vec<T> {
    fn text(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let items: Vec<String> = self
            .iter()
            .map(|item| match item.text() {
                Some(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
                None => "NULL".into(),
            })
            .collect();
        Some(format!("{{{}}}", items.join(",")))
    }
}

/// Rows of one page, by the table and columns they go to.
#[derive(Default)]
pub(super) struct Out(pub(super) BTreeMap<&'static str, String>);

impl Out {
    fn row(&mut self, into: &'static str, fields: &[&dyn Field]) {
        let out = self.0.entry(into).or_default();
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            match field.text() {
                None => out.push_str("\\N"),
                Some(text) => {
                    for c in text.chars() {
                        match c {
                            '\\' => out.push_str("\\\\"),
                            '\t' => out.push_str("\\t"),
                            '\n' => out.push_str("\\n"),
                            '\r' => out.push_str("\\r"),
                            // PostgreSQL text cannot hold one.
                            '\0' => {}
                            c => out.push(c),
                        }
                    }
                }
            }
        }
        out.push('\n');
    }

    pub(super) async fn flush(&mut self, conn: &mut PgConnection) -> Result<()> {
        for (into, rows) in std::mem::take(&mut self.0) {
            copy(conn, into, &rows).await?;
        }
        Ok(())
    }
}

pub(super) async fn copy(conn: &mut PgConnection, into: &str, rows: &str) -> Result<()> {
    let mut copy = conn.copy_in_raw(&format!("COPY {into} FROM STDIN")).await?;
    copy.send(rows.as_bytes()).await?;
    copy.finish()
        .await
        .with_context(|| format!("copy into {into}"))?;
    Ok(())
}

fn filled(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn uuid(value: &str) -> Result<Option<Uuid>> {
    filled(value)
        .map(|v| v.parse().with_context(|| format!("not a UUID: {v}")))
        .transpose()
}

fn int(value: u32) -> Result<i32> {
    i32::try_from(value).context("number too large")
}

fn short(value: usize) -> Result<i16> {
    i16::try_from(value).context("list or lookup table too long")
}

fn text(list: &[String], i: usize) -> &str {
    list.get(i).map_or("", String::as_str)
}

// ---- Lookup tables ------------------------------------------------------

/// What is already numbered. New entries are written with the page that first
/// uses them. A failed page ends the command, so these never run ahead.
#[derive(Default)]
pub(super) struct Known {
    terms: HashMap<(i16, String, Option<Uuid>), i16>,
    genres: HashMap<(Option<Uuid>, String, String), i32>,
    link_types: HashMap<(i16, i16, Option<Uuid>, String), i16>,
    /// Credits by `credit_hash`: all of them for the load, those of one
    /// packet for an update.
    pub(super) credits: HashMap<Uuid, i32>,
    /// The highest credit number in use.
    pub(super) last_credit: i32,
}

/// One credited artist.
#[derive(Clone)]
pub(super) struct Named {
    pub(super) artist: Uuid,
    pub(super) name: String,
    pub(super) join: String,
}

pub(super) fn credit_of(ids: &[Uuid], names: &[String], joins: &[String]) -> Vec<Named> {
    ids.iter()
        .enumerate()
        .map(|(i, &artist)| Named {
            artist,
            name: text(names, i).to_owned(),
            join: text(joins, i).to_owned(),
        })
        .collect()
}

impl Known {
    pub(super) async fn load(conn: &mut PgConnection) -> Result<Self> {
        let mut known = Self::default();
        let terms: Vec<(i16, i16, String, Option<Uuid>)> =
            sqlx::query_as("SELECT id,family,name,mbid FROM mb.term")
                .fetch_all(&mut *conn)
                .await?;
        for (id, family, name, mbid) in terms {
            known.terms.insert((family, name, mbid), id);
        }
        let genres: Vec<(i32, Option<Uuid>, String, Option<String>)> =
            sqlx::query_as("SELECT id,mbid,name,note FROM mb.genre")
                .fetch_all(&mut *conn)
                .await?;
        for (id, mbid, name, note) in genres {
            known
                .genres
                .insert((mbid, name, note.unwrap_or_default()), id);
        }
        let types: Vec<(i16, i16, i16, Option<Uuid>, String)> =
            sqlx::query_as("SELECT id,kind0,kind1,mbid,name FROM mb.link_type")
                .fetch_all(&mut *conn)
                .await?;
        for (id, a, b, mbid, name) in types {
            known.link_types.insert((a, b, mbid, name), id);
        }
        Ok(known)
    }

    /// The number of a repeated value. Nothing for an empty one.
    fn term(&mut self, out: &mut Out, family: i16, name: &str, id: &str) -> Result<Option<i16>> {
        let mbid = uuid(id)?;
        if name.is_empty() && mbid.is_none() {
            return Ok(None);
        }
        let key = (family, name.to_owned(), mbid);
        if let Some(&id) = self.terms.get(&key) {
            return Ok(Some(id));
        }
        let id = short(self.terms.len() + 1)?;
        out.row(
            "mb.term(id,family,mbid,name)",
            &[&id, &family, &mbid, &name],
        );
        self.terms.insert(key, id);
        Ok(Some(id))
    }

    fn genre(&mut self, out: &mut Out, mbid: Option<Uuid>, name: &str, note: &str) -> Result<i32> {
        let key = (mbid, name.to_owned(), note.to_owned());
        if let Some(&id) = self.genres.get(&key) {
            return Ok(id);
        }
        let id = i32::try_from(self.genres.len() + 1)?;
        out.row(
            "mb.genre(id,mbid,name,note)",
            &[&id, &mbid, &name, &filled(note)],
        );
        self.genres.insert(key, id);
        Ok(id)
    }

    fn link_type(
        &mut self,
        out: &mut Out,
        kind0: i16,
        kind1: i16,
        mbid: Option<Uuid>,
        name: &str,
    ) -> Result<i16> {
        let key = (kind0, kind1, mbid, name.to_owned());
        if let Some(&id) = self.link_types.get(&key) {
            return Ok(id);
        }
        let id = short(self.link_types.len() + 1)?;
        out.row(
            "mb.link_type(id,kind0,kind1,mbid,name)",
            &[&id, &kind0, &kind1, &mbid, &name],
        );
        self.link_types.insert(key, id);
        Ok(id)
    }

    /// The number of a distinct artist credit.
    fn credit(&mut self, out: &mut Out, credit: &[Named], refs: &Found) -> Result<Option<i32>> {
        if credit.is_empty() {
            return Ok(None);
        }
        let hash = credit_hash(credit)?;
        if let Some(&id) = self.credits.get(&hash) {
            return Ok(Some(id));
        }
        self.last_credit = self
            .last_credit
            .checked_add(1)
            .context("too many credits")?;
        let id = self.last_credit;
        out.row("mb.credit(id)", &[&id]);
        out.row("mb.load_credit(hash,id)", &[&hash, &id]);
        for (position, part) in credit.iter().enumerate() {
            out.row(
                "mb.credit_artist(credit,position,artist,name,join_phrase)",
                &[
                    &id,
                    &short(position)?,
                    &refs.id("artist", part.artist)?,
                    &part.name,
                    &filled(&part.join),
                ],
            );
        }
        self.credits.insert(hash, id);
        Ok(Some(id))
    }
}

pub(super) fn credit_hash(credit: &[Named]) -> Result<Uuid> {
    let mut hash = Sha256::new();
    for part in credit {
        hash.update(part.artist.as_bytes());
        for value in [&part.name, &part.join] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
    }
    Ok(Uuid::from_slice(&hash.finalize()[..16])?)
}

// ---- References ---------------------------------------------------------

/// Records that the rows of a page refer to, with a name for each.
#[derive(Default)]
pub(super) struct Refs(BTreeMap<(i16, Uuid), String>);

/// Their numbers and titles.
#[derive(Default)]
pub(super) struct Found(pub(super) HashMap<(i16, Uuid), (i32, String)>);

impl Refs {
    pub(super) fn add(&mut self, kind: i16, mbid: Uuid, name: &str) {
        let held = self.0.entry((kind, mbid)).or_default();
        if held.is_empty() {
            name.clone_into(held);
        }
    }

    pub(super) fn named(&mut self, kind: &str, mbid: Uuid, name: &str) -> Result<()> {
        self.add(kind_id(kind)?, mbid, name);
        Ok(())
    }

    pub(super) fn credit(&mut self, credit: &[Named]) -> Result<()> {
        for part in credit {
            self.named("artist", part.artist, &part.name)?;
        }
        Ok(())
    }

    /// Number every reference. One that has no record gets a row without a
    /// sequence, which keeps its ID and name. Returns how many were new.
    pub(super) async fn resolve(self, conn: &mut PgConnection) -> Result<(Found, u64)> {
        let url = kind_id("url")?;
        let mut found = Found::default();
        let mut added = 0;
        for addresses in [false, true] {
            let mut kinds = Vec::new();
            let mut mbids = Vec::new();
            let mut names = Vec::new();
            for (&(kind, mbid), name) in &self.0 {
                if (kind == url) == addresses {
                    kinds.push(kind);
                    mbids.push(mbid);
                    names.push(name.replace('\0', ""));
                }
            }
            if mbids.is_empty() {
                continue;
            }
            let (insert, select) = if addresses {
                (
                    "INSERT INTO mb.url(mbid,address)
                     SELECT r.mbid,r.name FROM unnest($1::int2[],$2::uuid[],$3::text[]) r(kind,mbid,name)
                     ON CONFLICT (mbid) DO NOTHING",
                    "SELECT r.kind,r.mbid,u.id,u.address
                     FROM unnest($1::int2[],$2::uuid[]) r(kind,mbid) JOIN mb.url u USING (mbid)",
                )
            } else {
                (
                    "INSERT INTO mb.item(kind,mbid,title)
                     SELECT r.kind,r.mbid,r.name FROM unnest($1::int2[],$2::uuid[],$3::text[]) r(kind,mbid,name)
                     WHERE NOT EXISTS (SELECT 1 FROM mb.item i WHERE i.mbid=r.mbid AND i.kind=r.kind)",
                    "SELECT r.kind,r.mbid,i.id,i.title
                     FROM unnest($1::int2[],$2::uuid[]) r(kind,mbid)
                     JOIN mb.item i ON i.mbid=r.mbid AND i.kind=r.kind",
                )
            };
            let inserted = sqlx::query(insert)
                .bind(&kinds)
                .bind(&mbids)
                .bind(&names)
                .execute(&mut *conn)
                .await?
                .rows_affected();
            // An address is never a record of its own.
            if !addresses {
                added += inserted;
            }
            let rows: Vec<(i16, Uuid, i32, String)> = sqlx::query_as(select)
                .bind(&kinds)
                .bind(&mbids)
                .fetch_all(&mut *conn)
                .await?;
            for (kind, mbid, id, title) in rows {
                found.0.insert((kind, mbid), (id, title));
            }
        }
        Ok((found, added))
    }
}

impl Found {
    pub(super) fn get(&self, kind: i16, mbid: Uuid) -> Result<&(i32, String)> {
        self.0.get(&(kind, mbid)).context("unresolved reference")
    }

    pub(super) fn id(&self, kind: &str, mbid: Uuid) -> Result<i32> {
        Ok(self.get(kind_id(kind)?, mbid)?.0)
    }

    /// A reference and the name printed for it, where that is not the title.
    fn printed<'a>(
        &self,
        kind: &str,
        mbid: Option<Uuid>,
        name: &'a str,
    ) -> Result<(Option<i32>, Option<&'a str>)> {
        let Some(mbid) = mbid.filter(|id| !id.is_nil()) else {
            return Ok((None, None));
        };
        let (id, title) = self.get(kind_id(kind)?, mbid)?;
        Ok((Some(*id), (name != title).then_some(name)))
    }
}

// ---- Source rows --------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Item {
    batch: Uuid,
    pub(super) kind: String,
    pub(super) mbid: Uuid,
    pub(super) sequence: u64,
    pub(super) raw_bytes: u32,
    pub(super) title: String,
    pub(super) name_key: String,
    pub(super) sort_name: String,
    pub(super) annotation: String,
    pub(super) disambiguation: String,
    pub(super) date: String,
    pub(super) r#type: String,
    pub(super) type_id: String,
    pub(super) country: String,
    pub(super) credits: Vec<Uuid>,
    pub(super) credit_names: Texts,
    pub(super) credit_joins: Texts,
    pub(super) album_group: Option<Uuid>,
    pub(super) alias_names: Texts,
    pub(super) alias_sorts: Texts,
    pub(super) alias_locales: Texts,
    pub(super) alias_types: Texts,
    pub(super) alias_type_ids: Texts,
    pub(super) alias_primary: Vec<i8>,
    pub(super) alias_begins: Texts,
    pub(super) alias_ends: Texts,
    pub(super) alias_ended: Vec<bool>,
    pub(super) genre_names: Texts,
    pub(super) genre_ids: Texts,
    pub(super) genre_counts: Vec<i32>,
    pub(super) genre_notes: Texts,
    pub(super) tag_names: Texts,
    pub(super) tag_counts: Vec<i32>,
    pub(super) rating: Option<f32>,
    pub(super) votes: u32,
    pub(super) begin: String,
    pub(super) end: String,
    pub(super) ended: bool,
    pub(super) area: Option<Uuid>,
    pub(super) area_name: String,
    pub(super) begin_area: Option<Uuid>,
    pub(super) begin_area_name: String,
    pub(super) end_area: Option<Uuid>,
    pub(super) end_area_name: String,
    pub(super) gender: String,
    pub(super) gender_id: String,
    pub(super) ipis: Texts,
    pub(super) isnis: Texts,
    pub(super) label_code: Option<u32>,
    pub(super) iso1: Texts,
    pub(super) iso2: Texts,
    pub(super) iso3: Texts,
    pub(super) address: String,
    pub(super) latitude: Option<f64>,
    pub(super) longitude: Option<f64>,
    pub(super) setlist: String,
    pub(super) time: String,
    pub(super) cancelled: bool,
    pub(super) about: String,
    pub(super) primary_type: String,
    pub(super) primary_type_id: String,
    pub(super) secondary_types: Texts,
    pub(super) secondary_type_ids: Texts,
    pub(super) barcode: Option<String>,
    pub(super) asin: String,
    pub(super) packaging: String,
    pub(super) packaging_id: String,
    pub(super) status: String,
    pub(super) status_id: String,
    pub(super) quality: String,
    pub(super) language: String,
    pub(super) script: String,
    pub(super) event_dates: Texts,
    pub(super) event_areas: Vec<Uuid>,
    pub(super) event_area_names: Texts,
    pub(super) label_ids: Vec<Uuid>,
    pub(super) label_names: Texts,
    pub(super) catalog_numbers: Vec<Option<String>>,
    pub(super) cover_count: u32,
    pub(super) cover_artwork: bool,
    pub(super) cover_front: bool,
    pub(super) cover_back: bool,
    pub(super) cover_darkened: bool,
    pub(super) medium_ids: Vec<Uuid>,
    pub(super) medium_positions: Vec<u32>,
    pub(super) medium_titles: Texts,
    pub(super) medium_formats: Texts,
    pub(super) medium_format_ids: Texts,
    pub(super) medium_counts: Vec<u32>,
    pub(super) medium_offsets: Vec<Option<u32>>,
    pub(super) disc_media: Vec<u32>,
    pub(super) disc_ids: Texts,
    pub(super) disc_sectors: Vec<u32>,
    pub(super) disc_offsets: Vec<Vec<u32>>,
    pub(super) length: Option<u32>,
    pub(super) video: bool,
    pub(super) isrcs: Texts,
    pub(super) iswcs: Texts,
    pub(super) languages: Texts,
    pub(super) attribute_types: Texts,
    pub(super) attribute_type_ids: Texts,
    pub(super) attribute_values: Texts,
    pub(super) attribute_value_ids: Texts,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Track {
    batch: Uuid,
    pub(super) release: Uuid,
    pub(super) medium: u32,
    pub(super) part: String,
    pub(super) position: u32,
    pub(super) id: Uuid,
    pub(super) number: String,
    pub(super) title: String,
    pub(super) length: Option<u32>,
    pub(super) recording: Uuid,
    pub(super) credits: Vec<Uuid>,
    pub(super) credit_names: Texts,
    pub(super) credit_joins: Texts,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Link {
    batch: Uuid,
    pub(super) source_kind: String,
    pub(super) source: Uuid,
    pub(super) ord: u32,
    pub(super) r#type: String,
    pub(super) type_id: String,
    pub(super) direction: String,
    pub(super) target_kind: String,
    pub(super) target: Uuid,
    pub(super) target_name: String,
    pub(super) begin: String,
    pub(super) end: String,
    pub(super) ended: bool,
    pub(super) attributes: Texts,
    pub(super) attribute_ids: Texts,
    pub(super) value_names: Texts,
    pub(super) value_texts: Texts,
    pub(super) credit_attributes: Texts,
    pub(super) credit_texts: Texts,
    pub(super) ordering_key: Option<u32>,
    pub(super) source_credit: String,
    pub(super) target_credit: String,
}

/// One query for the rows of `key` from `from` on. The last key of a full page
/// may be cut short, so it is left for the next page.
async fn page<T: DeserializeOwned>(
    db: &ClickHouse,
    select: &str,
    order: &str,
    key: (&str, fn(&T) -> Uuid),
    from: Option<Uuid>,
    size: usize,
) -> Result<(Vec<T>, Option<Uuid>)> {
    let (column, of) = key;
    let after = from.map_or(String::new(), |id| format!(" AND {column}>=toUUID('{id}')"));
    let mut size = size;
    loop {
        let sql = format!(
            "{select}{after} ORDER BY {order} LIMIT {size} SETTINGS {SETTINGS} FORMAT JSONEachRow"
        );
        let mut attempt = 0;
        let answer = loop {
            match db.query_with_limit(&sql, &[], vec![], 1 << 30).await {
                Err(error) if transient(&error) && attempt < 6 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(5 * attempt)).await;
                }
                answer => break answer?,
            }
        };
        let mut rows = answer
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect::<Result<Vec<T>>>()?;
        if rows.len() < size {
            return Ok((rows, None));
        }
        let last = of(rows.last().context("empty page")?);
        let cut = rows.iter().position(|row| of(row) == last).unwrap_or(0);
        if cut == 0 {
            size *= 2;
            continue;
        }
        rows.truncate(cut);
        return Ok((rows, Some(last)));
    }
}

/// The pages of one query. The next is fetched while the last is written.
struct Pages<T> {
    ahead: Option<JoinHandle<Result<(Vec<T>, Option<Uuid>)>>>,
    fetch: Box<dyn Fn(Option<Uuid>) -> JoinHandle<Result<(Vec<T>, Option<Uuid>)>> + Send>,
}

impl<T: DeserializeOwned + Send + 'static> Pages<T> {
    fn new(
        db: &Arc<ClickHouse>,
        select: String,
        order: &'static str,
        key: (&'static str, fn(&T) -> Uuid),
        from: Option<Uuid>,
        size: usize,
    ) -> Self {
        let db = db.clone();
        let fetch = Box::new(move |from| {
            let (db, select) = (db.clone(), select.clone());
            tokio::spawn(async move { page(&db, &select, order, key, from, size).await })
        });
        Self {
            ahead: Some(fetch(from)),
            fetch,
        }
    }

    async fn next(&mut self) -> Result<(Vec<T>, Option<Uuid>)> {
        let (rows, next) = self.ahead.take().context("no page left")?.await??;
        self.ahead = next.map(|id| (self.fetch)(Some(id)));
        Ok((rows, next))
    }
}

// ---- Stages -------------------------------------------------------------

struct Loader<'a> {
    conn: &'a mut PgConnection,
    db: Arc<ClickHouse>,
    /// Published batches, in the order that numbers them.
    batches: Vec<Uuid>,
    list: String,
    known: Known,
    size: usize,
}

/// Where a batch stands in the published list.
fn number(batches: &[Uuid], id: Uuid) -> Result<i16> {
    short(
        batches
            .iter()
            .position(|b| *b == id)
            .context("row of an unknown batch")?,
    )
}

struct Stage {
    name: String,
    from: Option<Uuid>,
    rows: i64,
    stubs: i64,
    seconds: f64,
    bytes: i64,
}

async fn bytes(conn: &mut PgConnection) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(sum(pg_total_relation_size(c.oid)),0)::int8 FROM pg_class c
         JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='mb' AND c.relkind IN ('r','S')",
    )
    .fetch_one(conn)
    .await?)
}

impl Stage {
    /// Nothing when the stage is already finished.
    async fn open(conn: &mut PgConnection, name: String) -> Result<Option<Self>> {
        let size = bytes(conn).await?;
        sqlx::query(
            "INSERT INTO mb.load_stage(name,bytes) VALUES ($1,$2) ON CONFLICT (name) DO NOTHING",
        )
        .bind(&name)
        .bind(size)
        .execute(&mut *conn)
        .await?;
        let (done, from, rows, stubs, seconds, bytes): (bool, Option<Uuid>, i64, i64, f64, i64) =
            sqlx::query_as(
                "SELECT done,resume,rows,stubs,seconds,bytes FROM mb.load_stage WHERE name=$1",
            )
            .bind(&name)
            .fetch_one(conn)
            .await?;
        Ok((!done).then_some(Self {
            name,
            from,
            rows,
            stubs,
            seconds,
            bytes,
        }))
    }

    async fn save(&self, conn: &mut PgConnection, done: bool) -> Result<()> {
        static SHOWN: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if !done && now >= SHOWN.load(Relaxed) + 20 {
            SHOWN.store(now, Relaxed);
            // ClickHouse sorts IDs by their second half, which starts with two fixed
            // bits and is spread evenly after them.
            let place = self.from.map_or(0.0, |id| {
                ((id.as_u128() as u64) << 2) as f64 / u64::MAX as f64
            });
            eprintln!(
                "{} · {:.1}% · {} rows · {:.0} s",
                self.name,
                place * 100.0,
                self.rows,
                self.seconds
            );
        }
        sqlx::query(
            "UPDATE mb.load_stage SET done=$2,resume=$3,rows=$4,stubs=$5,seconds=$6 WHERE name=$1",
        )
        .bind(&self.name)
        .bind(done)
        .bind(self.from)
        .bind(self.rows)
        .bind(self.stubs)
        .bind(self.seconds)
        .execute(&mut *conn)
        .await?;
        if done {
            // Sizes of the whole schema, so staging tables count too.
            let grown = bytes(conn).await? - self.bytes;
            eprintln!(
                "{} · {} rows · {} referenced without a record · {:.0} s · {:+.2} GB",
                self.name,
                self.rows,
                self.stubs,
                self.seconds,
                grown as f64 / 1e9
            );
        }
        Ok(())
    }
}

impl Loader<'_> {
    async fn items(&mut self, kind: &str) -> Result<()> {
        let Some(mut stage) = Stage::open(self.conn, format!("items:{kind}")).await? else {
            return Ok(());
        };
        let select = format!(
            "SELECT * EXCEPT(kind,search_text,description,credit_key) FROM heya_mb_item
             WHERE kind='{kind}' AND batch IN ({})",
            self.list
        );
        // Releases carry their discs, and are far larger than the rest.
        let size = if kind == "release" {
            self.size / 4
        } else {
            self.size
        };
        let mut pages = Pages::<Item>::new(
            &self.db,
            select,
            "mbid",
            ("mbid", |row| row.mbid),
            stage.from,
            size.max(1),
        );
        loop {
            let started = Instant::now();
            let (rows, next) = pages.next().await?;
            // The newest version counts. Of equal ones, take the document of
            // its own over the copy inside a release.
            let mut newest: Vec<(Item, i16)> = Vec::new();
            for row in rows {
                let batch = number(&self.batches, row.batch)?;
                let rank = (row.sequence, row.raw_bytes, batch);
                match newest.last_mut() {
                    Some((held, held_batch)) if held.mbid == row.mbid => {
                        if rank > (held.sequence, held.raw_bytes, *held_batch) {
                            (*held, *held_batch) = (row, batch);
                        }
                    }
                    _ => newest.push((row, batch)),
                }
            }
            let mut tx = self.conn.begin().await?;
            let mut refs = Refs::default();
            for (row, _) in &newest {
                item_refs(&mut refs, row)?;
            }
            let (found, stubs) = refs.resolve(&mut tx).await?;
            let numbers: Vec<i32> = sqlx::query_scalar(
                "SELECT nextval('mb.node')::int4 FROM generate_series(1,$1::int4)",
            )
            .bind(i32::try_from(newest.len())?)
            .fetch_all(&mut *tx)
            .await?;
            let mut out = Out::default();
            let count = newest.len();
            for ((row, batch), id) in newest.into_iter().zip(numbers) {
                out.row("mb.load_winner(id,batch)", &[&id, &batch]);
                item(&mut self.known, &mut out, &found, kind, id, row)
                    .with_context(|| format!("{kind} number {id}"))?;
            }
            out.flush(&mut tx).await?;
            stage.rows += count as i64;
            stage.stubs += stubs as i64;
            stage.seconds += started.elapsed().as_secs_f64();
            stage.from = next;
            stage.save(&mut tx, next.is_none()).await?;
            tx.commit().await?;
            if next.is_none() {
                return Ok(());
            }
        }
    }

    /// The winning batch and number of each of these records.
    async fn winners(
        conn: &mut PgConnection,
        kind: &str,
        mbids: &[Uuid],
    ) -> Result<HashMap<Uuid, (i32, i16)>> {
        let rows: Vec<(Uuid, i32, i16)> = sqlx::query_as(
            "SELECT i.mbid,i.id,w.batch FROM unnest($1::uuid[]) r(mbid)
             JOIN mb.item i ON i.mbid=r.mbid AND i.kind=$2 JOIN mb.load_winner w ON w.id=i.id",
        )
        .bind(mbids)
        .bind(kind_id(kind)?)
        .fetch_all(conn)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(mbid, id, batch)| (mbid, (id, batch)))
            .collect())
    }

    async fn tracks(&mut self) -> Result<()> {
        let Some(mut stage) = Stage::open(self.conn, "tracks".into()).await? else {
            return Ok(());
        };
        let select = format!(
            "SELECT * EXCEPT(sequence) FROM heya_mb_track WHERE batch IN ({})",
            self.list
        );
        let mut pages = Pages::<Track>::new(
            &self.db,
            select,
            "release,batch",
            ("release", |row| row.release),
            stage.from,
            self.size * 4,
        );
        loop {
            let started = Instant::now();
            let (rows, next) = pages.next().await?;
            let mut tx = self.conn.begin().await?;
            let mut releases: Vec<Uuid> = rows.iter().map(|t| t.release).collect();
            releases.dedup();
            let winners = Self::winners(&mut tx, "release", &releases).await?;
            let mut kept = Vec::with_capacity(rows.len());
            let mut refs = Refs::default();
            for t in rows {
                let batch = number(&self.batches, t.batch)?;
                let Some(&(release, _)) = winners.get(&t.release).filter(|w| w.1 == batch) else {
                    continue;
                };
                refs.named("recording", t.recording, &t.title)?;
                refs.credit(&credit_of(&t.credits, &t.credit_names, &t.credit_joins))?;
                kept.push((release, t));
            }
            let (found, stubs) = refs.resolve(&mut tx).await?;
            let count = kept.len();
            let mut out = Out::default();
            track_rows(&mut tx, &mut self.known, &mut out, &found, kept).await?;
            out.flush(&mut tx).await?;
            stage.rows += count as i64;
            stage.stubs += stubs as i64;
            stage.seconds += started.elapsed().as_secs_f64();
            stage.from = next;
            stage.save(&mut tx, next.is_none()).await?;
            tx.commit().await?;
            if next.is_none() {
                return Ok(());
            }
        }
    }

    async fn links(&mut self, kind: &str) -> Result<()> {
        let Some(mut stage) = Stage::open(self.conn, format!("links:{kind}")).await? else {
            return Ok(());
        };
        let select = format!(
            "SELECT * EXCEPT(sequence,source_kind) FROM heya_mb_link
             WHERE source_kind='{kind}' AND batch IN ({})",
            self.list
        );
        let source_kind = kind_id(kind)?;
        let mut pages = Pages::<Link>::new(
            &self.db,
            select,
            "source,batch,ord",
            ("source", |row| row.source),
            stage.from,
            self.size * 4,
        );
        loop {
            let started = Instant::now();
            let (rows, next) = pages.next().await?;
            let mut tx = self.conn.begin().await?;
            let mut sources: Vec<Uuid> = rows.iter().map(|l| l.source).collect();
            sources.dedup();
            let winners = Self::winners(&mut tx, kind, &sources).await?;
            let mut kept = Vec::with_capacity(rows.len());
            let mut refs = Refs::default();
            for l in rows {
                let batch = number(&self.batches, l.batch)?;
                let Some(&(source, _)) = winners.get(&l.source).filter(|w| w.1 == batch) else {
                    continue;
                };
                let target_kind = kind_id(&l.target_kind)?;
                refs.add(target_kind, l.target, &l.target_name);
                kept.push((source, target_kind, l));
            }
            let (found, stubs) = refs.resolve(&mut tx).await?;
            let mut out = Out::default();
            let count = kept.len();
            for (source, target_kind, l) in kept {
                link_row(
                    &mut self.known,
                    &mut out,
                    &found,
                    (source, source_kind),
                    target_kind,
                    l,
                )
                .with_context(|| format!("links of {kind}"))?;
            }
            out.flush(&mut tx).await?;
            stage.rows += count as i64;
            stage.stubs += stubs as i64;
            stage.seconds += started.elapsed().as_secs_f64();
            stage.from = next;
            stage.save(&mut tx, next.is_none()).await?;
            tx.commit().await?;
            if next.is_none() {
                return Ok(());
            }
        }
    }

    /// Run a stage that is plain SQL, in one transaction.
    async fn sql(&mut self, name: &str, statements: &[&'static str]) -> Result<()> {
        let Some(mut stage) = Stage::open(self.conn, name.into()).await? else {
            return Ok(());
        };
        let started = Instant::now();
        let mut tx = self.conn.begin().await?;
        sqlx::raw_sql("SET LOCAL work_mem='512MB'; SET LOCAL maintenance_work_mem='1GB'")
            .execute(&mut *tx)
            .await?;
        for &statement in statements {
            stage.rows += sqlx::raw_sql(statement)
                .execute(&mut *tx)
                .await
                .with_context(|| name.to_owned())?
                .rows_affected() as i64;
        }
        stage.seconds += started.elapsed().as_secs_f64();
        stage.save(&mut tx, true).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every populated column needs a table to go to. Fail before loading if
    /// some kind has a value in a column that its tables lack.
    async fn preflight(&mut self) -> Result<()> {
        let Some(mut stage) = Stage::open(self.conn, "preflight".into()).await? else {
            return Ok(());
        };
        let started = Instant::now();
        const HOMES: &[(&str, &str, &str)] = &[
            ("date", "date!=''", "release release-group recording"),
            (
                "life span",
                "begin!='' OR `end`!='' OR ended",
                "area artist event label place",
            ),
            (
                "area",
                "area IS NOT NULL OR area_name!=''",
                "artist label place",
            ),
            (
                "begin or end area",
                "begin_area IS NOT NULL OR end_area IS NOT NULL OR begin_area_name!='' OR end_area_name!=''",
                "artist",
            ),
            ("gender", "gender!='' OR gender_id!=''", "artist"),
            (
                "IPI or ISNI",
                "notEmpty(ipis) OR notEmpty(isnis)",
                "artist label",
            ),
            ("label_code", "label_code IS NOT NULL", "label"),
            (
                "ISO codes",
                "notEmpty(iso1) OR notEmpty(iso2) OR notEmpty(iso3)",
                "area",
            ),
            (
                "address or coordinates",
                "address!='' OR latitude IS NOT NULL OR longitude IS NOT NULL",
                "place",
            ),
            (
                "set list, time or cancelled",
                "setlist!='' OR time!='' OR cancelled",
                "event",
            ),
            ("about", "about!=''", "instrument"),
            (
                "release group types",
                "primary_type!='' OR primary_type_id!='' OR notEmpty(secondary_types) OR notEmpty(secondary_type_ids)",
                "release-group",
            ),
            (
                "release fields",
                "barcode IS NOT NULL OR asin!='' OR packaging!='' OR packaging_id!='' OR status!='' OR status_id!=''
                 OR quality!='' OR script!='' OR album_group IS NOT NULL OR notEmpty(event_dates) OR notEmpty(label_ids)
                 OR cover_count>0 OR cover_artwork OR cover_front OR cover_back OR cover_darkened
                 OR notEmpty(medium_ids) OR notEmpty(disc_ids)",
                "release",
            ),
            ("language", "language!=''", "release work"),
            (
                "work fields",
                "notEmpty(languages) OR notEmpty(iswcs) OR notEmpty(attribute_types)",
                "work",
            ),
            (
                "recording fields",
                "length IS NOT NULL OR video OR notEmpty(isrcs)",
                "recording",
            ),
        ];
        let counts: Vec<String> = HOMES
            .iter()
            .map(|(_, has, _)| format!("countIf({has})"))
            .collect();
        let answer = self
            .db
            .query(
                &format!(
                    "SELECT kind,{} FROM heya_mb_item WHERE batch IN ({}) GROUP BY kind
                     SETTINGS {SETTINGS} FORMAT TSV",
                    counts.join(","),
                    self.list
                ),
                &[],
                vec![],
            )
            .await?;
        let mut homeless = String::new();
        for line in answer.lines() {
            let mut fields = line.split('\t');
            let kind = fields.next().unwrap_or_default();
            kind_id(kind)?;
            for ((what, _, kinds), count) in HOMES.iter().zip(fields) {
                if count != "0" && !kinds.split(' ').any(|k| k == kind) {
                    write!(homeless, "\n  {kind}: {what} on {count} rows")?;
                }
            }
        }
        ensure!(
            homeless.is_empty(),
            "these values have no column to go to, so nothing was loaded:{homeless}"
        );
        stage.seconds += started.elapsed().as_secs_f64();
        stage.save(self.conn, true).await
    }
}

/// The records that the rows of one record refer to.
pub(super) fn item_refs(refs: &mut Refs, row: &Item) -> Result<()> {
    refs.credit(&credit_of(
        &row.credits,
        &row.credit_names,
        &row.credit_joins,
    ))?;
    for (area, name) in [
        (row.area, &row.area_name),
        (row.begin_area, &row.begin_area_name),
        (row.end_area, &row.end_area_name),
    ] {
        if let Some(area) = area {
            refs.named("area", area, name)?;
        }
    }
    if let Some(group) = row.album_group {
        refs.named("release-group", group, "")?;
    }
    for (i, &area) in row.event_areas.iter().enumerate() {
        if !area.is_nil() {
            refs.named("area", area, text(&row.event_area_names, i))?;
        }
    }
    for (i, &label) in row.label_ids.iter().enumerate() {
        if !label.is_nil() {
            refs.named("label", label, text(&row.label_names, i))?;
        }
    }
    Ok(())
}

/// The rows of the tracks of releases, given by their numbers. What a track
/// shares with its recording is left out, so recordings must be up to date.
pub(super) async fn track_rows(
    conn: &mut PgConnection,
    known: &mut Known,
    out: &mut Out,
    found: &Found,
    mut kept: Vec<(i32, Track)>,
) -> Result<()> {
    let songs: Vec<i32> = kept
        .iter()
        .map(|(_, t)| found.id("recording", t.recording))
        .collect::<Result<_>>()?;
    let songs: HashMap<i32, (Option<i32>, Option<i32>)> =
        sqlx::query_as::<_, (i32, Option<i32>, Option<i32>)>(
            "SELECT i.id,i.credit,r.length FROM mb.item i
             LEFT JOIN mb.recording r ON r.id=i.id WHERE i.id=ANY($1)",
        )
        .bind(&songs)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, credit, length)| (id, (credit, length)))
        .collect();
    kept.sort_by_key(|(release, t)| (*release, t.medium, t.position, t.id));
    let (mut last, mut ord) = (0, 0usize);
    for (release, t) in kept {
        ord = if release == last { ord + 1 } else { 0 };
        last = release;
        let (recording, title) = found.get(kind_id("recording")?, t.recording)?;
        let (song_credit, song_length) =
            songs.get(recording).copied().context("missing recording")?;
        let credit = known.credit(
            out,
            &credit_of(&t.credits, &t.credit_names, &t.credit_joins),
            &found,
        )?;
        let length = t.length.map(int).transpose()?;
        let part: i16 = match t.part.as_str() {
            "pregap" => 0,
            "track" => 1,
            "data" => 2,
            other => bail!("unknown track part {other}"),
        };
        out.row(
            "mb.track(release,ord,recording,medium,part,position,mbid,number,title,length,credit)",
            &[
                &release,
                &short(ord)?,
                recording,
                &int(t.medium)?,
                &part,
                &int(t.position)?,
                &t.id,
                &(t.number != t.position.to_string()).then_some(&t.number),
                &(t.title != *title).then_some(&t.title),
                &(length != song_length).then(|| length.unwrap_or(-1)),
                &(credit != song_credit).then(|| credit.unwrap_or(0)),
            ],
        );
    }
    Ok(())
}

/// One end's view of a relationship, for `mb.load_link`.
pub(super) fn link_row(
    known: &mut Known,
    out: &mut Out,
    found: &Found,
    (source, source_kind): (i32, i16),
    target_kind: i16,
    l: Link,
) -> Result<()> {
    let backward = match l.direction.as_str() {
        "forward" => false,
        "backward" => true,
        other => bail!("unknown link direction {other:?} on {}", l.source),
    };
    let (target, title) = found.get(target_kind, l.target)?;
    let name = (l.target_name != *title).then_some(&l.target_name);
    let (a, b, kind0, kind1) = if backward {
        (*target, source, target_kind, source_kind)
    } else {
        (source, *target, source_kind, target_kind)
    };
    let link_type = known.link_type(out, kind0, kind1, uuid(&l.type_id)?, &l.r#type)?;
    let mut attributes = Vec::with_capacity(l.attributes.len());
    for (i, name) in l.attributes.iter().enumerate() {
        attributes.push(known.term(out, family::ATTRIBUTE, name, text(&l.attribute_ids, i))?);
    }
    let mut named = |out: &mut Out, names: &[String]| {
        names
            .iter()
            .map(|name| known.term(out, family::ATTRIBUTE, name, ""))
            .collect::<Result<Vec<_>>>()
    };
    let value_names = named(out, &l.value_names)?;
    let credit_names = named(out, &l.credit_attributes)?;
    let (source_credit, target_credit) = (filled(&l.source_credit), filled(&l.target_credit));
    let (credit_a, credit_b, name_a, name_b) = if backward {
        (target_credit, source_credit, name, None)
    } else {
        (source_credit, target_credit, None, name)
    };
    out.row(
        "mb.load_link(a,b,type,side,ord,ordering_key,ended,begin_date,end_date,attributes,\
             value_names,value_texts,credit_names,credit_texts,credit_a,credit_b,name_a,name_b)",
        &[
            &a,
            &b,
            &link_type,
            &backward,
            &int(l.ord)?,
            &l.ordering_key.map(int).transpose()?,
            &l.ended,
            &filled(&l.begin),
            &filled(&l.end),
            &attributes,
            &value_names,
            &l.value_texts,
            &credit_names,
            &l.credit_texts,
            &credit_a,
            &credit_b,
            &name_a,
            &name_b,
        ],
    );
    Ok(())
}

/// The rows of one record.
pub(super) fn item(
    known: &mut Known,
    out: &mut Out,
    found: &Found,
    kind: &str,
    id: i32,
    r: Item,
) -> Result<()> {
    let kind_no = kind_id(kind)?;
    let credit = known.credit(
        out,
        &credit_of(&r.credits, &r.credit_names, &r.credit_joins),
        found,
    )?;
    let category = known.term(out, family::TYPE, &r.r#type, &r.type_id)?;
    let country = known.term(out, family::COUNTRY, &r.country, "")?;
    out.row(
        "mb.item(id,sequence,credit,raw_bytes,votes,rating,kind,type,country,mbid,title,sort_name,disambiguation,name_key)",
        &[
            &id,
            &i32::try_from(r.sequence)?,
            &credit,
            &int(r.raw_bytes)?,
            &(r.votes > 0).then_some(int(r.votes)?),
            &r.rating,
            &kind_no,
            &category,
            &country,
            &r.mbid,
            &r.title,
            &filled(&r.sort_name),
            &filled(&r.disambiguation),
            &filled(&r.name_key),
        ],
    );
    if !r.annotation.is_empty() {
        out.row("mb.note(item,text)", &[&id, &r.annotation]);
    }

    for (i, name) in r.alias_names.iter().enumerate() {
        let sort = text(&r.alias_sorts, i);
        let locale = known.term(out, family::LOCALE, text(&r.alias_locales, i), "")?;
        let alias_type = known.term(
            out,
            family::ALIAS_TYPE,
            text(&r.alias_types, i),
            text(&r.alias_type_ids, i),
        )?;
        out.row(
            "mb.alias(item,ord,kind,locale,type,is_primary,ended,name,sort_name,begin_date,end_date)",
            &[
                &id,
                &short(i)?,
                &kind_no,
                &locale,
                &alias_type,
                &r.alias_primary.get(i).filter(|p| **p >= 0).map(|p| *p == 1),
                &r.alias_ended.get(i).copied().unwrap_or_default(),
                name,
                &(sort != name).then_some(sort),
                &filled(text(&r.alias_begins, i)),
                &filled(text(&r.alias_ends, i)),
            ],
        );
    }
    const ITEM_GENRE: &str = "mb.item_genre(item,genre,votes,ord,is_tag)";
    for (i, name) in r.genre_names.iter().enumerate() {
        let genre = known.genre(
            out,
            uuid(text(&r.genre_ids, i))?,
            name,
            text(&r.genre_notes, i),
        )?;
        let votes = r.genre_counts.get(i).copied().unwrap_or_default();
        out.row(ITEM_GENRE, &[&id, &genre, &votes, &short(i)?, &false]);
    }
    for (i, name) in r.tag_names.iter().enumerate() {
        let genre = known.genre(out, None, name, "")?;
        let votes = r.tag_counts.get(i).copied().unwrap_or_default();
        out.row(ITEM_GENRE, &[&id, &genre, &votes, &short(i)?, &true]);
    }

    let begin = filled(&r.begin);
    let end = filled(&r.end);
    let lived = begin.is_some() || end.is_some() || r.ended;
    let (area, area_name) = found.printed("area", r.area, &r.area_name)?;
    match kind {
        "artist" => {
            let (begin_area, begin_area_name) =
                found.printed("area", r.begin_area, &r.begin_area_name)?;
            let (end_area, end_area_name) = found.printed("area", r.end_area, &r.end_area_name)?;
            let gender = known.term(out, family::GENDER, &r.gender, &r.gender_id)?;
            out.row(
                "mb.artist(id,area,begin_area,end_area,gender,ended,begin_date,end_date,area_name,begin_area_name,end_area_name,ipis,isnis)",
                &[
                    &id,
                    &area,
                    &begin_area,
                    &end_area,
                    &gender,
                    &r.ended,
                    &begin,
                    &end,
                    &area_name,
                    &begin_area_name,
                    &end_area_name,
                    &r.ipis,
                    &r.isnis,
                ],
            );
        }
        "label" => out.row(
            "mb.label(id,area,label_code,ended,begin_date,end_date,area_name,ipis,isnis)",
            &[
                &id,
                &area,
                &r.label_code.map(int).transpose()?,
                &r.ended,
                &begin,
                &end,
                &area_name,
                &r.ipis,
                &r.isnis,
            ],
        ),
        "area" if lived || !(r.iso1.is_empty() && r.iso2.is_empty() && r.iso3.is_empty()) => out
            .row(
                "mb.area(id,ended,begin_date,end_date,iso1,iso2,iso3)",
                &[&id, &r.ended, &begin, &end, &r.iso1, &r.iso2, &r.iso3],
            ),
        "place" => out.row(
            "mb.place(id,latitude,longitude,area,ended,begin_date,end_date,area_name,address)",
            &[
                &id,
                &r.latitude,
                &r.longitude,
                &area,
                &r.ended,
                &begin,
                &end,
                &area_name,
                &filled(&r.address),
            ],
        ),
        "event" => out.row(
            "mb.event(id,ended,cancelled,begin_date,end_date,start_time,setlist)",
            &[
                &id,
                &r.ended,
                &r.cancelled,
                &begin,
                &end,
                &filled(&r.time),
                &filled(&r.setlist),
            ],
        ),
        "instrument" if !r.about.is_empty() => {
            out.row("mb.instrument(id,description)", &[&id, &r.about]);
        }
        "work" => {
            let language = known.term(out, family::LANGUAGE, &r.language, "")?;
            let languages = r
                .languages
                .iter()
                .map(|name| known.term(out, family::LANGUAGE, name, ""))
                .collect::<Result<Vec<_>>>()?;
            if language.is_some() || !languages.is_empty() || !r.iswcs.is_empty() {
                out.row(
                    "mb.work(id,language,languages,iswcs)",
                    &[&id, &language, &languages, &r.iswcs],
                );
            }
            for (i, name) in r.attribute_types.iter().enumerate() {
                let category = known.term(
                    out,
                    family::WORK_ATTRIBUTE,
                    name,
                    text(&r.attribute_type_ids, i),
                )?;
                out.row(
                    "mb.work_attribute(work,ord,type,value_id,value)",
                    &[
                        &id,
                        &short(i)?,
                        &category,
                        &uuid(text(&r.attribute_value_ids, i))?,
                        &filled(text(&r.attribute_values, i)),
                    ],
                );
            }
        }
        "recording"
            if r.length.is_some() || r.video || !r.date.is_empty() || !r.isrcs.is_empty() =>
        {
            out.row(
                "mb.recording(id,length,video,date,isrcs)",
                &[
                    &id,
                    &r.length.map(int).transpose()?,
                    &r.video,
                    &filled(&r.date),
                    &r.isrcs,
                ],
            );
        }
        "release-group" => {
            let primary = known.term(out, family::PRIMARY, &r.primary_type, &r.primary_type_id)?;
            ensure!(
                r.secondary_type_ids.len() <= r.secondary_types.len(),
                "more secondary type IDs than names"
            );
            let secondary = r
                .secondary_types
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    known.term(out, family::SECONDARY, name, text(&r.secondary_type_ids, i))
                })
                .collect::<Result<Vec<_>>>()?;
            out.row(
                "mb.release_group(id,primary_type,secondary_types,date)",
                &[&id, &primary, &secondary, &filled(&r.date)],
            );
        }
        "release" => release(known, out, found, id, r)?,
        _ => {}
    }
    Ok(())
}

fn release(known: &mut Known, out: &mut Out, found: &Found, id: i32, r: Item) -> Result<()> {
    let group = r
        .album_group
        .map(|g| found.id("release-group", g))
        .transpose()?;
    let status = known.term(out, family::STATUS, &r.status, &r.status_id)?;
    let packaging = known.term(out, family::PACKAGING, &r.packaging, &r.packaging_id)?;
    let quality = known.term(out, family::QUALITY, &r.quality, "")?;
    let language = known.term(out, family::LANGUAGE, &r.language, "")?;
    let script = known.term(out, family::SCRIPT, &r.script, "")?;
    out.row(
        "mb.release(id,album_group,cover_count,status,packaging,quality,language,script,cover_artwork,cover_front,cover_back,cover_darkened,date,barcode,asin)",
        &[
            &id,
            &group,
            &int(r.cover_count)?,
            &status,
            &packaging,
            &quality,
            &language,
            &script,
            &r.cover_artwork,
            &r.cover_front,
            &r.cover_back,
            &r.cover_darkened,
            &filled(&r.date),
            &r.barcode,
            &filled(&r.asin),
        ],
    );
    for (i, date) in r.event_dates.iter().enumerate() {
        let (area, name) = found.printed(
            "area",
            r.event_areas.get(i).copied(),
            text(&r.event_area_names, i),
        )?;
        out.row(
            "mb.release_event(release,ord,area,date,area_name)",
            &[&id, &short(i)?, &area, &filled(date), &name],
        );
    }
    for (i, &label) in r.label_ids.iter().enumerate() {
        let (label, name) = found.printed("label", Some(label), text(&r.label_names, i))?;
        out.row(
            "mb.release_label(release,ord,label,label_name,catalog_number)",
            &[
                &id,
                &short(i)?,
                &label,
                &name,
                &r.catalog_numbers.get(i).cloned().flatten(),
            ],
        );
    }
    for (i, &mbid) in r.medium_ids.iter().enumerate() {
        let format = known.term(
            out,
            family::FORMAT,
            text(&r.medium_formats, i),
            text(&r.medium_format_ids, i),
        )?;
        out.row(
            "mb.medium(release,ord,position,track_count,track_offset,format,mbid,title)",
            &[
                &id,
                &short(i)?,
                &int(r.medium_positions.get(i).copied().unwrap_or_default())?,
                &int(r.medium_counts.get(i).copied().unwrap_or_default())?,
                &r.medium_offsets
                    .get(i)
                    .copied()
                    .flatten()
                    .map(int)
                    .transpose()?,
                &format,
                &(!mbid.is_nil()).then_some(mbid),
                &filled(text(&r.medium_titles, i)),
            ],
        );
    }
    for (i, disc) in r.disc_ids.iter().enumerate() {
        let offsets = r
            .disc_offsets
            .get(i)
            .into_iter()
            .flatten()
            .map(|&n| int(n))
            .collect::<Result<Vec<_>>>()?;
        out.row(
            "mb.disc(release,ord,medium_position,sectors,disc_id,offsets)",
            &[
                &id,
                &short(i)?,
                &int(r.disc_media.get(i).copied().unwrap_or_default())?,
                &int(r.disc_sectors.get(i).copied().unwrap_or_default())?,
                disc,
                &offsets,
            ],
        );
    }
    Ok(())
}

// ---- The command --------------------------------------------------------

/// Tables that only the load uses.
const STAGING: &str = "
CREATE TABLE IF NOT EXISTS mb.load_stage (
    name text PRIMARY KEY, done boolean NOT NULL DEFAULT false, resume uuid,
    rows bigint NOT NULL DEFAULT 0, stubs bigint NOT NULL DEFAULT 0,
    seconds double precision NOT NULL DEFAULT 0, bytes bigint NOT NULL);
CREATE TABLE IF NOT EXISTS mb.load_batch (ord smallint PRIMARY KEY, id uuid NOT NULL);
";
/// The two ends of relationships before they are paired.
pub(super) const LINK_STAGING: &str = "
CREATE TABLE mb.load_link (
    a integer, b integer, ord integer, ordering_key integer, type smallint, side boolean,
    ended boolean, begin_date text, end_date text, attributes smallint[],
    value_names smallint[], value_texts text[], credit_names smallint[], credit_texts text[],
    credit_a text, credit_b text, name_a text, name_b text);
";
const WORKING: &str = "
CREATE TABLE IF NOT EXISTS mb.load_winner (id integer PRIMARY KEY, batch smallint NOT NULL);
CREATE TABLE IF NOT EXISTS mb.load_credit (hash uuid NOT NULL, id integer NOT NULL);
";

/// Pair the two ends. Rows that agree in everything but the printed names are
/// one relationship. Where the ends differ, both rows stay.
pub(super) const MERGE: &[&str] = &[
    "CREATE UNLOGGED TABLE mb.load_merged AS
     WITH numbered AS (
         SELECT *, row_number() OVER (PARTITION BY a,b,type,side,ordering_key,ended,begin_date,end_date,
             attributes,value_names,value_texts,credit_names,credit_texts,credit_a,credit_b ORDER BY ord) AS n
         FROM mb.load_link)
     SELECT (row_number() OVER (ORDER BY a,b,type))::int4 AS id, a, b, type,
         max(ord) FILTER (WHERE NOT side) AS ord_a, max(ord) FILTER (WHERE side) AS ord_b,
         ordering_key, ended, begin_date, end_date, attributes, value_names, value_texts,
         credit_names, credit_texts, credit_a, credit_b, max(name_a) AS name_a, max(name_b) AS name_b
     FROM numbered
     GROUP BY a,b,type,ordering_key,ended,begin_date,end_date,attributes,value_names,value_texts,
         credit_names,credit_texts,credit_a,credit_b,n",
    "DROP TABLE mb.load_link",
    "INSERT INTO mb.link(id,a,b,ord_a,ord_b,type)
     SELECT id,a,b,ord_a,ord_b,type FROM mb.load_merged ORDER BY id",
    "INSERT INTO mb.link_detail
     SELECT id,ordering_key,ended,begin_date,end_date,attributes,value_names,value_texts,
         credit_names,credit_texts,credit_a,credit_b,name_a,name_b
     FROM mb.load_merged
     WHERE ended OR num_nonnulls(ordering_key,begin_date,end_date,attributes,value_names,value_texts,
         credit_names,credit_texts,credit_a,credit_b,name_a,name_b)>0
     ORDER BY id",
    "DROP TABLE mb.load_merged",
];

pub(super) async fn run(conn: &mut PgConnection, restart: bool, size: usize) -> Result<()> {
    store::lock(conn).await?;
    let db = Arc::new(ClickHouse::connect()?);
    let manifest = Manifest::load(&db).await?;
    manifest.verify(&db).await?;
    let checkpoint = manifest
        .checkpoint
        .as_ref()
        .context("no published ClickHouse mirror")?;
    ensure!(!manifest.batches.is_empty(), "empty publication manifest");
    let batches: Vec<Uuid> = manifest.batches.iter().map(|b| b.id).collect();

    if restart {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql("DROP SCHEMA mb CASCADE")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    sqlx::raw_sql(STAGING).execute(&mut *conn).await?;
    let held: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM mb.load_batch ORDER BY ord")
        .fetch_all(&mut *conn)
        .await?;
    if held.is_empty() {
        let used: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mb.item)")
            .fetch_one(&mut *conn)
            .await?;
        ensure!(!used, "mb holds data that this command did not load");
        sqlx::query(
            "INSERT INTO mb.load_batch(ord,id)
             SELECT (n-1)::int2,id FROM unnest($1::uuid[]) WITH ORDINALITY b(id,n)",
        )
        .bind(&batches)
        .execute(&mut *conn)
        .await?;
    } else {
        ensure!(
            held == batches,
            "ClickHouse has published other batches since this load began, start over with --restart"
        );
    }
    let finished: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mb.load_stage WHERE name='done' AND done)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if finished {
        eprintln!("Already loaded. Use --restart to load again.");
        return Ok(());
    }
    sqlx::raw_sql(WORKING).execute(&mut *conn).await?;
    let staged: bool = sqlx::query_scalar("SELECT to_regclass('mb.load_link') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    let merged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mb.load_stage WHERE name='merge-links' AND done)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !staged && !merged {
        sqlx::raw_sql(LINK_STAGING).execute(&mut *conn).await?;
    }
    // Index lookups for the rows of a page, never a scan of 59 million.
    sqlx::raw_sql("SET enable_seqscan=off")
        .execute(&mut *conn)
        .await?;
    let mut known = Known::load(conn).await?;
    let credits: Vec<(Uuid, i32)> = sqlx::query_as("SELECT hash,id FROM mb.load_credit")
        .fetch_all(&mut *conn)
        .await?;
    known.last_credit = credits.iter().map(|c| c.1).max().unwrap_or_default();
    known.credits = credits.into_iter().collect();
    let mut loader = Loader {
        conn,
        db,
        list: ids(batches.iter().copied()),
        batches,
        known,
        size,
    };
    loader.preflight().await?;
    for kind in ORDER {
        loader.items(kind).await?;
    }
    sqlx::raw_sql("ANALYZE mb.item; ANALYZE mb.load_winner; ANALYZE mb.recording")
        .execute(&mut *loader.conn)
        .await?;
    loader.tracks().await?;
    for kind in ORDER {
        loader.links(kind).await?;
    }
    loader.known = Known::default();
    sqlx::raw_sql("SET enable_seqscan=on")
        .execute(&mut *loader.conn)
        .await?;
    loader.sql("merge-links", MERGE).await?;

    if let Some(mut stage) = Stage::open(loader.conn, "updates".into()).await? {
        let mut tx = loader.conn.begin().await?;
        let mut updates: BTreeMap<i64, (bool, Option<Vec<String>>, Vec<String>)> = BTreeMap::new();
        updates.entry(checkpoint.snapshot).or_default().0 = true;
        updates.entry(checkpoint.sequence).or_default();
        for (&n, missing) in &manifest.gaps {
            updates.entry(n).or_default().2 = missing.clone();
        }
        for entry in updates.values_mut() {
            entry.1 = Some(checkpoint.kinds.clone());
        }
        for (n, (snapshot, kinds, missing)) in updates {
            sqlx::query(
                "INSERT INTO mb.update(sequence,snapshot,kinds,missing) VALUES ($1,$2,$3,$4)",
            )
            .bind(i32::try_from(n)?)
            .bind(snapshot)
            .bind(kinds)
            .bind((!missing.is_empty()).then_some(missing))
            .execute(&mut *tx)
            .await?;
            stage.rows += 1;
        }
        stage.save(&mut tx, true).await?;
        tx.commit().await?;
    }

    let clean: String = INDEXES
        .lines()
        .filter(|line| !line.starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    // The statements live as long as the program, as sqlx asks of plain SQL.
    let statements = clean.leak().split(';').map(str::trim);
    for (n, statement) in statements.filter(|s| !s.is_empty()).enumerate() {
        loader.sql(&format!("index:{n}"), &[statement]).await?;
    }
    loader.sql("analyze", &["ANALYZE"]).await?;
    let without_reads: bool = sqlx::query_scalar("SELECT to_regclass('mb.artist_rank') IS NULL")
        .fetch_one(&mut *loader.conn)
        .await?;
    if without_reads {
        sqlx::raw_sql(READS).execute(&mut *loader.conn).await?;
    }

    let missing: Vec<(i16, i64)> = sqlx::query_as(
        "SELECT kind,count(*) FROM mb.item WHERE sequence IS NULL GROUP BY kind ORDER BY kind",
    )
    .fetch_all(&mut *loader.conn)
    .await?;
    for (kind, count) in missing {
        let name = usize::try_from(kind).ok().and_then(|k| KINDS.get(k));
        eprintln!(
            "Referenced without a record · {} {count}",
            name.copied().unwrap_or_default()
        );
    }
    let (single, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE ord_a IS NULL OR ord_b IS NULL),count(*) FROM mb.link",
    )
    .fetch_one(&mut *loader.conn)
    .await?;
    eprintln!("Relationships · {total} · {single} listed by one end only");
    loader
        .sql("done", &["DROP TABLE mb.load_winner, mb.load_credit"])
        .await?;
    eprintln!(
        "Loaded · schema mb {:.1} GB",
        bytes(loader.conn).await? as f64 / 1e9
    );
    Ok(())
}
