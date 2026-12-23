//! Write the documents of MusicBrainz records to the tables, as a difference:
//! only rows that are not held already are removed or added. One transaction
//! takes one packet, or one page of a full export.
//!
//! Only rows of MusicBrainz and of the music tables are touched. A record that
//! goes away leaves its item behind as a name, for whatever points at it.
use super::{
    TYPES, kinds,
    lookups::{Known, family},
    rows::{Item, Link, Out, Track},
    stream::Rows,
};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection, PgConnection, Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

const PROVIDER: &str = "musicbrainz";
/// Credited on so much that its latest release says nothing.
const VARIOUS_ARTISTS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

/// What one writer remembers between transactions.
#[derive(Default)]
pub(super) struct Writer {
    known: Known,
    /// Artist credits by what they say.
    credits: HashMap<Uuid, i32>,
}

impl Writer {
    pub(super) async fn load(conn: &mut PgConnection) -> Result<Self> {
        Ok(Self {
            known: Known::load(conn).await?,
            credits: HashMap::new(),
        })
    }
}

/// An hourly packet, to be noted as applied together with its rows.
pub(super) struct Packet<'a> {
    pub missing: &'a [String],
}

pub(super) struct Counts {
    pub records: usize,
    pub new: usize,
    /// Items that are different now, which media servers hear about.
    pub changed: usize,
    pub tracks: usize,
    pub links: usize,
    /// The items of the records written.
    pub ids: Vec<i32>,
}

fn parse<T: DeserializeOwned>(rows: &[u8]) -> Result<Vec<T>> {
    rows.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| Ok(serde_json::from_slice(line)?))
        .collect()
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
    i16::try_from(value).context("list too long")
}

fn text(list: &[String], i: usize) -> &str {
    list.get(i).map_or("", String::as_str)
}

/// A year, month or day, which is all that `items.date` takes.
fn date(value: &str) -> Option<&str> {
    let parts: Vec<&str> = value.split('-').collect();
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    (parts.len() <= 3 && digits(parts[0], 4) && parts[1..].iter().all(|p| digits(p, 2)))
        .then_some(value)
}

// ---- Staged rows --------------------------------------------------------

/// Put rows in a temporary table `new_<table>` with these columns of `table`.
async fn stage(conn: &mut PgConnection, table: &str, columns: &str, out: &mut Out) -> Result<()> {
    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS new_{table};
         CREATE TEMP TABLE new_{table} ON COMMIT DROP AS SELECT {columns} FROM {table} WITH NO DATA"
    )))
    .execute(&mut *conn)
    .await?;
    out.flush_as(conn, table, &format!("new_{table}({columns})"))
        .await?;
    sqlx::raw_sql(AssertSqlSafe(format!("ANALYZE new_{table}")))
        .execute(conn)
        .await?;
    Ok(())
}

fn prefixed(alias: &str, columns: &str) -> String {
    columns
        .split(',')
        .map(|c| format!("{alias}.{}", c.trim()))
        .collect::<Vec<_>>()
        .join(",")
}

/// Change the rows that have one row for each item. Returns those changed.
async fn change(
    conn: &mut PgConnection,
    table: &str,
    key: &str,
    columns: &str,
    also: &str,
    out: &mut Out,
) -> Result<Vec<i32>> {
    stage(conn, table, &format!("{key},{columns}"), out).await?;
    let (old, new) = (prefixed("o", columns), prefixed("n", columns));
    // The import gave what nobody rated a rating without votes. It says nothing,
    // so it is no change either.
    let old = old.replace(
        "o.rating",
        "CASE WHEN o.votes IS NOT NULL THEN o.rating END",
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE {table} o SET ({columns}{also_name})=ROW({new}{also_value})
         FROM new_{table} n WHERE o.{key}=n.{key} AND ROW({old}) IS DISTINCT FROM ROW({new})
         RETURNING o.{key}",
        also_name = if also.is_empty() { "" } else { ",changed_at" },
        also_value = if also.is_empty() { "" } else { ",now()" },
    )))
    .fetch_all(conn)
    .await?)
}

/// Make the rows that the items of `scope` have in `table` those in `out`.
/// `ours` limits this to the rows that are MusicBrainz's own.
async fn replace(
    conn: &mut PgConnection,
    table: &str,
    owner: &str,
    columns: &str,
    ours: bool,
    scope: &[i32],
    out: &mut Out,
) -> Result<Vec<i32>> {
    stage(conn, table, columns, out).await?;
    let (old, new) = (prefixed("o", columns), prefixed("n", columns));
    let ours = if ours {
        "o.provider='musicbrainz' AND"
    } else {
        ""
    };
    let same = format!("n.{owner}=o.{owner} AND ROW({old}) IS NOT DISTINCT FROM ROW({new})");
    let mut changed: Vec<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
        "DELETE FROM {table} o WHERE o.{owner}=ANY($1) AND {ours}
             NOT EXISTS (SELECT 1 FROM new_{table} n WHERE {same})
         RETURNING o.{owner}"
    )))
    .bind(scope)
    .fetch_all(&mut *conn)
    .await?;
    let added: Vec<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO {table}({columns}) SELECT {new} FROM new_{table} n
         WHERE NOT EXISTS (SELECT 1 FROM {table} o WHERE o.{owner}=n.{owner} AND {same})
         RETURNING {owner}"
    )))
    .fetch_all(conn)
    .await?;
    changed.extend(added);
    Ok(changed)
}

// ---- References ---------------------------------------------------------

type Key = (&'static str, Uuid);

/// The item kind of a MusicBrainz kind that names items.
fn kind_of(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "area" => "area",
        "artist" => "artist",
        "event" => "event",
        "genre" => "genre",
        "instrument" => "instrument",
        "label" => "label",
        "mood" => "mood",
        "place" => "place",
        "recording" => "song",
        "release" => "release",
        "release-group" | "release_group" => "album",
        "series" => "series",
        "work" => "work",
        other => bail!("unknown kind {other}"),
    })
}

/// Records that rows name, with a name for each.
#[derive(Default)]
struct Refs(BTreeMap<Key, String>);

impl Refs {
    fn add(&mut self, kind: &'static str, mbid: Uuid, name: &str) {
        if mbid.is_nil() {
            return;
        }
        let held = self.0.entry((kind, mbid)).or_default();
        if held.is_empty() {
            *held = name.replace('\0', "");
        }
    }
}

struct Found {
    id: i32,
}

/// The items of these records. One that has none yet gets an item with the
/// name, and the rows in the table of its kind that others point at. Returns
/// how many are new.
async fn resolve(
    conn: &mut PgConnection,
    refs: &Refs,
    found: &mut HashMap<Key, Found>,
) -> Result<usize> {
    let wanted: Vec<(Key, &String)> = refs
        .0
        .iter()
        .filter(|(key, _)| !found.contains_key(*key))
        .map(|(key, name)| (*key, name))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let kinds: Vec<&str> = wanted.iter().map(|w| w.0.0).collect();
    let mbids: Vec<Uuid> = wanted.iter().map(|w| w.0.1).collect();
    look_up(conn, &kinds, &mbids, found).await?;
    let missing: Vec<&(Key, &String)> = wanted
        .iter()
        .filter(|w| !found.contains_key(&w.0))
        .collect();
    let new = missing.len();
    if new > 0 {
        let kinds: Vec<&str> = missing.iter().map(|w| w.0.0).collect();
        let mbids: Vec<Uuid> = missing.iter().map(|w| w.0.1).collect();
        let names: Vec<&str> = missing.iter().map(|w| w.1.as_str()).collect();
        sqlx::query(
            "INSERT INTO items(kind,title,uuid)
             SELECT k::item_kind,t,u FROM unnest($1::text[],$2::text[],$3::uuid[]) w(k,t,u)
             ON CONFLICT (uuid) DO NOTHING",
        )
        .bind(&kinds)
        .bind(&names)
        .bind(&mbids)
        .execute(&mut *conn)
        .await?;
        look_up(conn, &kinds, &mbids, found).await?;
        // MusicBrainz has a few IDs that two kinds use. The second gets an ID
        // of its own and is found by `external_ids`.
        for &&((kind, mbid), name) in &missing {
            if found.contains_key(&(kind, mbid)) {
                continue;
            }
            let id: i32 = sqlx::query_scalar(
                "WITH i AS (INSERT INTO items(kind,title) VALUES($1::item_kind,$2) RETURNING id)
                 INSERT INTO external_ids(item_id,kind,provider,value)
                 SELECT id,$1::item_kind,'musicbrainz',$3 FROM i RETURNING item_id",
            )
            .bind(kind)
            .bind(name)
            .bind(mbid.to_string())
            .fetch_one(&mut *conn)
            .await?;
            found.insert((kind, mbid), Found { id });
        }
    }
    // Only new items lack the row of their kind. Areas first: the others point
    // at them.
    let mut tables: BTreeMap<(bool, &str), Vec<i32>> = BTreeMap::new();
    for ((kind, mbid), _) in &missing {
        let of = kinds::of_item(kind).unwrap_or(kind);
        if let Some((table, _)) = kinds::table(of) {
            let id = found
                .get(&(*kind, *mbid))
                .context("unresolved reference")?
                .id;
            tables
                .entry((table != "areas", table))
                .or_default()
                .push(id);
        }
    }
    for ((_, table), ids) in tables {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {table}(item_id) SELECT unnest($1::int[]) ON CONFLICT (item_id) DO NOTHING"
        )))
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    }
    Ok(new)
}

async fn look_up(
    conn: &mut PgConnection,
    kinds: &[&str],
    mbids: &[Uuid],
    found: &mut HashMap<Key, Found>,
) -> Result<()> {
    let rows: Vec<(String, Uuid, i32)> =
        sqlx::query_as("SELECT kind::text,uuid,id FROM items WHERE uuid=ANY($1)")
            .bind(mbids)
            .fetch_all(&mut *conn)
            .await?;
    let ids: HashMap<(&str, Uuid), i32> = rows
        .iter()
        .map(|(kind, uuid, id)| ((kind.as_str(), *uuid), *id))
        .collect();
    let (mut other_kinds, mut others) = (Vec::new(), Vec::new());
    for (&kind, &mbid) in kinds.iter().zip(mbids) {
        if let Some(&id) = ids.get(&(kind, mbid)) {
            found
                .entry((static_kind(kind)?, mbid))
                .or_insert(Found { id });
        } else {
            other_kinds.push(kind);
            others.push(mbid.to_string());
        }
    }
    if others.is_empty() {
        return Ok(());
    }
    // The few that have an ID of their own.
    let rows: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT e.kind::text,e.value,e.item_id FROM unnest($1::text[],$2::text[]) w(k,v)
         CROSS JOIN LATERAL (SELECT kind,value,item_id FROM external_ids
             WHERE kind=w.k::item_kind AND provider='musicbrainz' AND value=w.v OFFSET 0) e",
    )
    .bind(&other_kinds)
    .bind(&others)
    .fetch_all(conn)
    .await?;
    for (kind, mbid, id) in rows {
        found
            .entry((static_kind(&kind)?, Uuid::parse_str(&mbid)?))
            .or_insert(Found { id });
    }
    Ok(())
}

fn static_kind(kind: &str) -> Result<&'static str> {
    match kind {
        "song" => Ok("song"),
        "album" => Ok("album"),
        other => kind_of(other),
    }
}

fn id_of(found: &HashMap<Key, Found>, kind: &'static str, mbid: Uuid) -> Result<i32> {
    Ok(found.get(&(kind, mbid)).context("unresolved reference")?.id)
}

fn optional(
    found: &HashMap<Key, Found>,
    kind: &'static str,
    mbid: Option<Uuid>,
) -> Result<Option<i32>> {
    mbid.filter(|id| !id.is_nil())
        .map(|id| id_of(found, kind, id))
        .transpose()
}

// ---- Artist credits -----------------------------------------------------

/// One credited artist.
struct Named<'a> {
    artist: Uuid,
    name: &'a str,
    join: &'a str,
}

fn credit_of<'a>(ids: &[Uuid], names: &'a [String], joins: &'a [String]) -> Vec<Named<'a>> {
    ids.iter()
        .enumerate()
        .map(|(i, &artist)| Named {
            artist,
            name: text(names, i),
            join: text(joins, i),
        })
        .collect()
}

fn hash(credit: &[Named]) -> Result<Uuid> {
    let mut hash = Sha256::new();
    for part in credit {
        hash.update(part.artist.as_bytes());
        for value in [part.name, part.join] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
    }
    Ok(Uuid::from_slice(&hash.finalize()[..16])?)
}

impl Writer {
    fn credit(&self, credit: &[Named]) -> Result<Option<i32>> {
        if credit.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            *self
                .credits
                .get(&hash(credit)?)
                .context("unnumbered artist credit")?,
        ))
    }

    /// Find the credits that are held, and add the others.
    async fn number(
        &mut self,
        conn: &mut PgConnection,
        credits: Vec<Vec<Named<'_>>>,
        found: &HashMap<Key, Found>,
    ) -> Result<()> {
        let mut wanted: BTreeMap<Uuid, Vec<Named>> = BTreeMap::new();
        for credit in credits {
            if credit.is_empty() {
                continue;
            }
            let key = hash(&credit)?;
            if !self.credits.contains_key(&key) {
                wanted.insert(key, credit);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let wanted: Vec<(Uuid, Vec<Named>)> = wanted.into_iter().collect();
        let (mut numbers, mut positions, mut artists, mut names, mut joins) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (number, (_, credit)) in wanted.iter().enumerate() {
            for (position, part) in credit.iter().enumerate() {
                numbers.push(i32::try_from(number)?);
                positions.push(short(position)?);
                artists.push(id_of(found, "artist", part.artist)?);
                names.push(part.name.replace('\0', ""));
                joins.push(Some(part.join.replace('\0', "")).filter(|j| !j.is_empty()));
            }
        }
        let held: Vec<(i32, i32)> = sqlx::query_as(
            "WITH want AS MATERIALIZED (
                 SELECT * FROM unnest($1::int[],$2::int2[],$3::int[],$4::text[],$5::text[])
                     w(n,position,artist_id,name,join_phrase)),
             size AS (SELECT n,count(*) AS parts FROM want GROUP BY n)
             SELECT f.n,min(c.artist_credit_id) FROM want f
             JOIN size s ON s.n=f.n
             JOIN artist_credit_names c ON c.artist_id=f.artist_id AND c.position=0
                  AND c.name=f.name AND coalesce(c.join_phrase,'')=coalesce(f.join_phrase,'')
             WHERE f.position=0
               AND s.parts=(SELECT count(*) FROM artist_credit_names a
                            WHERE a.artist_credit_id=c.artist_credit_id)
               AND (s.parts=1 OR NOT EXISTS (SELECT 1 FROM want w WHERE w.n=f.n AND NOT EXISTS (
                        SELECT 1 FROM artist_credit_names a
                        WHERE a.artist_credit_id=c.artist_credit_id AND a.position=w.position
                          AND a.artist_id=w.artist_id AND a.name=w.name
                          AND a.join_phrase IS NOT DISTINCT FROM w.join_phrase)))
             GROUP BY f.n",
        )
        .bind(&numbers)
        .bind(&positions)
        .bind(&artists)
        .bind(&names)
        .bind(&joins)
        .fetch_all(&mut *conn)
        .await?;
        for (n, id) in held {
            self.credits.insert(wanted[usize::try_from(n)?].0, id);
        }
        let new: Vec<&(Uuid, Vec<Named>)> = wanted
            .iter()
            .filter(|w| !self.credits.contains_key(&w.0))
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        let ids: Vec<i32> = sqlx::query_scalar(
            "INSERT INTO artist_credits(id)
             SELECT nextval(pg_get_serial_sequence('artist_credits','id'))
             FROM generate_series(1,$1) RETURNING id",
        )
        .bind(i32::try_from(new.len())?)
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Out::default();
        for ((key, credit), id) in new.into_iter().zip(ids) {
            for (position, part) in credit.iter().enumerate() {
                out.row(
                    "artist_credit_names(artist_credit_id,artist_id,position,name,join_phrase)",
                    &[
                        &id,
                        &id_of(found, "artist", part.artist)?,
                        &short(position)?,
                        &part.name,
                        &filled(part.join),
                    ],
                );
            }
            self.credits.insert(*key, id);
        }
        out.flush(conn).await
    }
}

// ---- Relationships ------------------------------------------------------

/// What a relationship says beyond its two ends and its type.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Detail {
    ordering: Option<i32>,
    ended: bool,
    begin: Option<String>,
    end: Option<String>,
    attributes: Vec<Option<i16>>,
    values: Vec<Option<i16>>,
    texts: Vec<String>,
    credited: Vec<Option<i16>>,
    names: Vec<String>,
    from_name: Option<String>,
    to_name: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Relationship {
    from: i32,
    to: i32,
    kind: i16,
    detail: Detail,
}

/// One row of `links`, with its place in the lists of its two ends.
struct Held {
    id: Option<i32>,
    relationship: Relationship,
    was: [Option<i32>; 2],
    now: [Option<i32>; 2],
}

/// The end that lists a relationship: 0 for `from`, 1 for `to`.
struct End {
    relationship: Relationship,
    side: usize,
    position: i32,
}

/// What these links say besides their two ends.
async fn details(conn: &mut PgConnection, links: &[i32]) -> Result<HashMap<i32, Detail>> {
    let rows = sqlx::query(
        "SELECT link_id,ordering,ended,begin_date,end_date,attribute_ids,value_ids,
             attribute_values,credited_ids,credited_names,from_name,to_name
         FROM link_details WHERE link_id=ANY($1)",
    )
    .bind(links)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            let list = |name: &str| -> Result<Vec<Option<i16>>> {
                Ok(row
                    .try_get::<Option<Vec<Option<i16>>>, _>(name)?
                    .unwrap_or_default())
            };
            let detail = Detail {
                ordering: row.try_get("ordering")?,
                ended: row.try_get("ended")?,
                begin: row.try_get("begin_date")?,
                end: row.try_get("end_date")?,
                attributes: list("attribute_ids")?,
                values: list("value_ids")?,
                texts: row
                    .try_get::<Option<Vec<String>>, _>("attribute_values")?
                    .unwrap_or_default(),
                credited: list("credited_ids")?,
                names: row
                    .try_get::<Option<Vec<String>>, _>("credited_names")?
                    .unwrap_or_default(),
                from_name: row.try_get("from_name")?,
                to_name: row.try_get("to_name")?,
            };
            Ok((row.try_get("link_id")?, detail))
        })
        .collect()
}

/// Replace what the records of `scope` list. A relationship is one row for
/// both ends, so it stays while the other end lists it. Returns the records of
/// which the list changed.
async fn relationships(
    conn: &mut PgConnection,
    scope: &HashSet<i32>,
    mut ends: Vec<End>,
) -> Result<Vec<i32>> {
    let ids: Vec<i32> = scope.iter().copied().collect();
    // Links and their details in two reads. Joined, PostgreSQL goes through all
    // 43 million of them once a packet names an artist with thousands.
    let mut rows: Vec<(i32, i32, i32, i16, Option<i32>, Option<i32>)> = sqlx::query_as(
        "SELECT id,from_id,to_id,type_id,from_position,to_position FROM links
         WHERE from_id=ANY($1) OR to_id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    rows.sort_unstable_by_key(|r| r.0);
    let mut details = details(conn, &rows.iter().map(|r| r.0).collect::<Vec<_>>()).await?;
    let mut held = Vec::with_capacity(rows.len());
    let mut same: HashMap<Relationship, Vec<usize>> = HashMap::new();
    for (id, from, to, kind, from_position, to_position) in rows {
        let relationship = Relationship {
            from,
            to,
            kind,
            detail: details.remove(&id).unwrap_or_default(),
        };
        let was = [from_position, to_position];
        let now = [
            was[0].filter(|_| !scope.contains(&relationship.from)),
            was[1].filter(|_| !scope.contains(&relationship.to)),
        ];
        same.entry(relationship.clone())
            .or_default()
            .push(held.len());
        held.push(Held {
            id: Some(id),
            relationship,
            was,
            now,
        });
    }
    ends.sort_by_key(|e| (e.relationship.from, e.relationship.to, e.side, e.position));
    for end in ends {
        let slots = same.entry(end.relationship.clone()).or_default();
        let free = |i: &&usize| held[**i].now[end.side].is_none();
        let slot = slots
            .iter()
            .filter(free)
            .find(|i| held[**i].was[end.side] == Some(end.position))
            .or_else(|| slots.iter().find(free))
            .copied();
        let slot = slot.unwrap_or_else(|| {
            slots.push(held.len());
            held.push(Held {
                id: None,
                relationship: end.relationship,
                was: [None, None],
                now: [None, None],
            });
            held.len() - 1
        });
        // One more link moves all that follow it in the list. Nothing reads the
        // order, so a link keeps the place it was first given.
        held[slot].now[end.side] = held[slot].was[end.side].or(Some(end.position));
    }

    let mut changed = Vec::new();
    let mut gone = Vec::new();
    let (mut moved, mut from, mut to) = (Vec::new(), Vec::new(), Vec::new());
    let mut new = Vec::new();
    for link in held {
        if link.id.is_some() && link.was == link.now {
            continue;
        }
        changed.extend(
            [link.relationship.from, link.relationship.to]
                .into_iter()
                .filter(|id| scope.contains(id)),
        );
        match link.id {
            Some(id) if link.now == [None, None] => gone.push(id),
            Some(id) => {
                moved.push(id);
                from.push(link.now[0]);
                to.push(link.now[1]);
            }
            None => new.push(link),
        }
    }
    sqlx::query("DELETE FROM links WHERE id=ANY($1)")
        .bind(&gone)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE links l SET from_position=m.f,to_position=m.t
         FROM unnest($1::int[],$2::int[],$3::int[]) m(id,f,t) WHERE l.id=m.id",
    )
    .bind(&moved)
    .bind(&from)
    .bind(&to)
    .execute(&mut *conn)
    .await?;
    if new.is_empty() {
        return Ok(changed);
    }
    let numbers: Vec<i32> = sqlx::query_scalar(
        "SELECT nextval(pg_get_serial_sequence('links','id'))::int FROM generate_series(1,$1)",
    )
    .bind(i32::try_from(new.len())?)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Out::default();
    let mut details = Out::default();
    for (link, id) in new.into_iter().zip(numbers) {
        let r = link.relationship;
        out.row(
            "links(id,from_id,to_id,from_position,to_position,type_id)",
            &[&id, &r.from, &r.to, &link.now[0], &link.now[1], &r.kind],
        );
        let d = r.detail;
        if d != Detail::default() {
            details.row(
                "link_details(link_id,ordering,ended,begin_date,end_date,attribute_ids,value_ids,\
                     attribute_values,credited_ids,credited_names,from_name,to_name)",
                &[
                    &id,
                    &d.ordering,
                    &d.ended,
                    &d.begin,
                    &d.end,
                    &d.attributes,
                    &d.values,
                    &d.texts,
                    &d.credited,
                    &d.names,
                    &d.from_name,
                    &d.to_name,
                ],
            );
        }
    }
    out.flush(conn).await?;
    details.flush(conn).await?;
    Ok(changed)
}

// ---- The documents of one transaction -----------------------------------

/// Columns of `items` that a record fills.
const ITEM: &str = "title,sort_title,disambiguation,date,rating,votes";
const TITLES: &str = "item_id,language_id,position,is_primary,provider,type,title,sort_title,\
                      begin_date,end_date";
const TRACKS: &str = "release_id,disc_id,song_id,artist_credit_id,length_ms,position,part,uuid,\
                      number,title";

/// The rows built from the documents, by table.
#[derive(Default)]
struct Built {
    items: Out,
    kinds: BTreeMap<&'static str, Out>,
    titles: Out,
    descriptions: Out,
    ratings: Out,
    genres: Out,
    websites: Out,
    attributes: Out,
    labels: Out,
    countries: Out,
    discs: Out,
    ends: Vec<End>,
}

impl Writer {
    /// The rows of one record.
    async fn record(
        &mut self,
        conn: &mut PgConnection,
        out: &mut Built,
        found: &HashMap<Key, Found>,
        (kind, id): (&'static str, i32),
        r: &Item,
    ) -> Result<()> {
        let of = kinds::of_item(kind).context("not a record kind")?;
        let when = match of {
            "artist" | "label" | "area" | "place" | "event" => date(&r.begin),
            "recording" | "release-group" | "release" => date(&r.date),
            _ => None,
        };
        let votes = (r.votes > 0).then_some(int(r.votes)?);
        out.items.row(
            "items",
            &[
                &id,
                &r.title,
                &filled(&r.sort_name),
                &filled(&r.disambiguation),
                &when,
                &r.rating
                    .filter(|_| votes.is_some())
                    .map(|v| (v * 2.0).clamp(0.0, 10.0)),
                &votes,
            ],
        );
        if let Some(rating) = r.rating {
            out.ratings.row(
                "ratings",
                &[&id, &votes, &rating, &5_i32, &PROVIDER, &PROVIDER],
            );
        }
        for (kind, value) in [("note", &r.annotation), ("overview", &r.about)] {
            if !value.is_empty() {
                out.descriptions.row(
                    "descriptions",
                    &[&id, &None::<i16>, &PROVIDER, &kind, value],
                );
            }
        }
        for (i, name) in r.alias_names.iter().enumerate() {
            let sort = text(&r.alias_sorts, i);
            let language = self
                .known
                .term(conn, family::LOCALE, text(&r.alias_locales, i), "")
                .await?;
            let category = match text(&r.alias_types, i).to_lowercase().as_str() {
                "search hint" => "search hint",
                "legal name" => "legal name",
                _ => "alias",
            };
            out.titles.row(
                "titles",
                &[
                    &id,
                    &language,
                    &short(i)?,
                    &(r.alias_primary.get(i) == Some(&1)),
                    &PROVIDER,
                    &category,
                    name,
                    &filled(sort).filter(|s| *s != name),
                    &filled(text(&r.alias_begins, i)),
                    &filled(text(&r.alias_ends, i)),
                ],
            );
        }
        let mut listed = HashSet::new();
        for (i, name) in r.genre_names.iter().enumerate() {
            let genre = self
                .known
                .genre(
                    conn,
                    "genre",
                    name,
                    text(&r.genre_notes, i),
                    uuid(text(&r.genre_ids, i))?,
                )
                .await?;
            if listed.insert(genre) {
                let votes = r.genre_counts.get(i).copied();
                out.genres
                    .row("item_genres", &[&id, &genre, &votes, &short(i)?, &PROVIDER]);
            }
        }
        for (i, name) in r.tag_names.iter().enumerate() {
            let genre = self.known.genre(conn, "tag", name, "", None).await?;
            if listed.insert(genre) {
                let votes = r.tag_counts.get(i).copied();
                out.genres
                    .row("item_genres", &[&id, &genre, &votes, &short(i)?, &PROVIDER]);
            }
        }

        let Some((table, _)) = kinds::table(of) else {
            return Ok(());
        };
        let category = self
            .known
            .term(conn, family::TYPE, &r.r#type, &r.type_id)
            .await?;
        let country = self
            .known
            .term(conn, family::COUNTRY, &r.country, "")
            .await?;
        let credit = self.credit(&credit_of(&r.credits, &r.credit_names, &r.credit_joins))?;
        let area = optional(found, "area", r.area)?;
        let end = filled(&r.end);
        let row = out.kinds.entry(table).or_default();
        match of {
            "area" => {
                let codes: Vec<String> = [&r.iso1, &r.iso2, &r.iso3]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                row.row(table, &[&id, &category, &r.ended, &end, &codes]);
            }
            "artist" => {
                let gender = self
                    .known
                    .term(conn, family::GENDER, &r.gender, &r.gender_id)
                    .await?;
                row.row(
                    table,
                    &[
                        &id,
                        &area,
                        &optional(found, "area", r.begin_area)?,
                        &optional(found, "area", r.end_area)?,
                        &category,
                        &gender,
                        &country,
                        &r.ended,
                        &end,
                        &r.ipis,
                        &r.isnis,
                    ],
                );
            }
            "label" => row.row(
                table,
                &[
                    &id,
                    &area,
                    &r.label_code.map(int).transpose()?,
                    &category,
                    &country,
                    &r.ended,
                    &end,
                    &r.ipis,
                    &r.isnis,
                ],
            ),
            "place" => row.row(
                table,
                &[
                    &id,
                    &r.latitude,
                    &r.longitude,
                    &area,
                    &category,
                    &r.ended,
                    &end,
                    &filled(&r.address),
                ],
            ),
            "event" => row.row(
                table,
                &[
                    &id,
                    &category,
                    &r.cancelled,
                    &end,
                    &filled(&r.time),
                    &filled(&r.setlist),
                ],
            ),
            "instrument" => row.row(table, &[&id, &category]),
            "work" => {
                let names: Vec<&String> = if r.languages.is_empty() {
                    Some(&r.language)
                        .filter(|l| !l.is_empty())
                        .into_iter()
                        .collect()
                } else {
                    r.languages.iter().collect()
                };
                let mut languages = Vec::new();
                for name in names {
                    languages.push(self.known.term(conn, family::LANGUAGE, name, "").await?);
                }
                row.row(table, &[&id, &category, &languages, &r.iswcs]);
                for (i, name) in r.attribute_types.iter().enumerate() {
                    let attribute = self
                        .known
                        .term(
                            conn,
                            family::WORK_ATTRIBUTE,
                            name,
                            text(&r.attribute_type_ids, i),
                        )
                        .await?;
                    out.attributes.row(
                        "work_attributes",
                        &[
                            &id,
                            &short(i)?,
                            &attribute,
                            &uuid(text(&r.attribute_value_ids, i))?,
                            &filled(text(&r.attribute_values, i)),
                        ],
                    );
                }
            }
            "recording" => row.row(
                table,
                &[
                    &id,
                    &credit,
                    &r.length.map(int).transpose()?,
                    &r.video,
                    &r.isrcs,
                ],
            ),
            "release-group" => {
                let primary = self
                    .known
                    .term(conn, family::PRIMARY, &r.primary_type, &r.primary_type_id)
                    .await?;
                let mut secondary = Vec::new();
                for (i, name) in r.secondary_types.iter().enumerate() {
                    let id = text(&r.secondary_type_ids, i);
                    secondary.push(self.known.term(conn, family::SECONDARY, name, id).await?);
                }
                row.row(table, &[&id, &credit, &primary, &secondary]);
            }
            "release" => {
                let status = self
                    .known
                    .term(conn, family::STATUS, &r.status, &r.status_id)
                    .await?;
                let packaging = self
                    .known
                    .term(conn, family::PACKAGING, &r.packaging, &r.packaging_id)
                    .await?;
                let quality = self
                    .known
                    .term(conn, family::QUALITY, &r.quality, "")
                    .await?;
                let language = self
                    .known
                    .term(conn, family::LANGUAGE, &r.language, "")
                    .await?;
                let script = self.known.term(conn, family::SCRIPT, &r.script, "").await?;
                row.row(
                    table,
                    &[
                        &id,
                        &optional(found, "album", r.album_group)?,
                        &credit,
                        &int(r.cover_count)?,
                        &status,
                        &packaging,
                        &quality,
                        &language,
                        &script,
                        &country,
                        &r.cover_front,
                        &r.cover_back,
                        &r.barcode,
                        &filled(&r.asin),
                    ],
                );
                for (i, when) in r.event_dates.iter().enumerate() {
                    let area = optional(found, "area", r.event_areas.get(i).copied())?;
                    out.countries.row(
                        "release_countries",
                        &[&id, &area, &short(i)?, &filled(when)],
                    );
                }
                for (i, &label) in r.label_ids.iter().enumerate() {
                    out.labels.row(
                        "release_labels",
                        &[
                            &id,
                            &optional(found, "label", Some(label))?,
                            &short(i)?,
                            &r.catalog_numbers.get(i).cloned().flatten(),
                        ],
                    );
                }
                let mut positions = HashSet::new();
                for (i, &mbid) in r.medium_ids.iter().enumerate() {
                    let position = r.medium_positions.get(i).copied().unwrap_or_default();
                    if !positions.insert(position) {
                        continue;
                    }
                    let format = self
                        .known
                        .term(
                            conn,
                            family::FORMAT,
                            text(&r.medium_formats, i),
                            text(&r.medium_format_ids, i),
                        )
                        .await?;
                    out.discs.row(
                        "discs",
                        &[
                            &id,
                            &short(position as usize)?,
                            &int(r.medium_counts.get(i).copied().unwrap_or_default())?,
                            &format,
                            &(!mbid.is_nil()).then_some(mbid),
                            &filled(text(&r.medium_titles, i)),
                        ],
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The end that a document gives of one relationship.
    async fn end(
        &mut self,
        conn: &mut PgConnection,
        found: &HashMap<Key, Found>,
        (source, source_kind): (i32, &'static str),
        l: &Link,
    ) -> Result<End> {
        let backward = match l.direction.as_str() {
            "forward" => false,
            "backward" => true,
            other => bail!("unknown link direction {other:?} on {}", l.source),
        };
        let target_kind = kind_of(&l.target_kind)?;
        let target = id_of(found, target_kind, l.target)?;
        let (from, to, from_kind, to_kind) = if backward {
            (target, source, target_kind, source_kind)
        } else {
            (source, target, source_kind, target_kind)
        };
        let kind = self
            .known
            .link_type(conn, from_kind, to_kind, uuid(&l.type_id)?, &l.r#type)
            .await?;
        let mut attributes = Vec::new();
        for (i, name) in l.attributes.iter().enumerate() {
            let id = text(&l.attribute_ids, i);
            attributes.push(self.known.term(conn, family::ATTRIBUTE, name, id).await?);
        }
        let mut values = Vec::new();
        for name in &l.value_names {
            values.push(self.known.term(conn, family::ATTRIBUTE, name, "").await?);
        }
        let mut credited = Vec::new();
        for name in &l.credit_attributes {
            credited.push(self.known.term(conn, family::ATTRIBUTE, name, "").await?);
        }
        let own = filled(&l.source_credit).map(str::to_owned);
        let other = filled(&l.target_credit).map(str::to_owned);
        let (from_name, to_name) = if backward { (other, own) } else { (own, other) };
        Ok(End {
            relationship: Relationship {
                from,
                to,
                kind,
                detail: Detail {
                    ordering: l.ordering_key.map(int).transpose()?,
                    ended: l.ended,
                    begin: filled(&l.begin).map(str::to_owned),
                    end: filled(&l.end).map(str::to_owned),
                    attributes,
                    values,
                    texts: l.value_texts.clone(),
                    credited,
                    names: l.credit_texts.clone(),
                    from_name,
                    to_name,
                },
            },
            side: usize::from(backward),
            position: int(l.ord)?,
        })
    }

    /// Write the records of `rows` as they are at packet `n`, in one
    /// transaction. `hashes` are those of the documents, by kind and ID.
    pub(super) async fn apply(
        &mut self,
        conn: &mut PgConnection,
        n: i64,
        rows: Rows,
        hashes: &HashMap<(&str, Uuid), i64>,
        packet: Option<Packet<'_>>,
    ) -> Result<Counts> {
        let sequence = i32::try_from(n)?;
        // One document for each record. The copy of a recording inside a
        // release has no size of its own and gives way to its own document.
        let mut documents: BTreeMap<Key, Item> = BTreeMap::new();
        for row in parse::<Item>(&rows.items)? {
            let key = (kind_of(&row.kind)?, row.mbid);
            if row.raw_bytes > 0 || !documents.contains_key(&key) {
                documents.insert(key, row);
            }
        }

        let mut tx = conn.begin().await?;
        sqlx::raw_sql("SET LOCAL work_mem='256MB'; SET LOCAL enable_seqscan=off")
            .execute(&mut *tx)
            .await?;
        let mut found = HashMap::new();
        let mut refs = Refs::default();
        for (&(kind, mbid), row) in &documents {
            refs.add(kind, mbid, &row.title);
        }
        resolve(&mut tx, &refs, &mut found).await?;
        let ids: Vec<i32> = found.values().map(|f| f.id).collect();
        let held: HashMap<i32, i32> = sqlx::query_as::<_, (i32, i32)>(
            "SELECT item_id,sequence FROM musicbrainz_records WHERE item_id=ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        // A late file must not undo a newer packet, nor a short copy a record.
        documents.retain(|key, row| {
            found
                .get(key)
                .and_then(|f| held.get(&f.id))
                .is_none_or(|&at| at <= sequence && !(key.0 == "song" && row.raw_bytes == 0))
        });
        let new = documents
            .keys()
            .filter(|k| found.get(*k).is_some_and(|f| !held.contains_key(&f.id)))
            .count();

        let mut seen = HashSet::new();
        let tracks: Vec<Track> = parse::<Track>(&rows.tracks)?
            .into_iter()
            .filter(|t| {
                documents.contains_key(&("release", t.release)) && seen.insert((t.release, t.id))
            })
            .collect();
        let mut links: BTreeMap<(&str, Uuid, u32), Link> = BTreeMap::new();
        for row in parse::<Link>(&rows.links)? {
            let source = (kind_of(&row.source_kind)?, row.source);
            if documents.contains_key(&source) {
                links.insert((source.0, source.1, row.ord), row);
            }
        }

        let mut refs = Refs::default();
        for row in documents.values() {
            for (i, &artist) in row.credits.iter().enumerate() {
                refs.add("artist", artist, text(&row.credit_names, i));
            }
            for (area, name) in [
                (row.area, &row.area_name),
                (row.begin_area, &row.begin_area_name),
                (row.end_area, &row.end_area_name),
            ] {
                if let Some(area) = area {
                    refs.add("area", area, name);
                }
            }
            if let Some(group) = row.album_group {
                refs.add("album", group, "");
            }
            for (i, &area) in row.event_areas.iter().enumerate() {
                refs.add("area", area, text(&row.event_area_names, i));
            }
            for (i, &label) in row.label_ids.iter().enumerate() {
                refs.add("label", label, text(&row.label_names, i));
            }
        }
        for t in &tracks {
            refs.add("song", t.recording, &t.title);
            for (i, &artist) in t.credits.iter().enumerate() {
                refs.add("artist", artist, text(&t.credit_names, i));
            }
        }
        for l in links.values().filter(|l| l.target_kind != "url") {
            refs.add(kind_of(&l.target_kind)?, l.target, &l.target_name);
        }
        resolve(&mut tx, &refs, &mut found).await?;

        let credits = documents
            .values()
            .map(|r| credit_of(&r.credits, &r.credit_names, &r.credit_joins))
            .chain(
                tracks
                    .iter()
                    .map(|t| credit_of(&t.credits, &t.credit_names, &t.credit_joins)),
            )
            .collect();
        self.number(&mut tx, credits, &found).await?;

        // Records of each kind, and every record written.
        let mut scope = Vec::with_capacity(documents.len());
        let mut of_table: BTreeMap<&str, Vec<i32>> = BTreeMap::new();
        let mut releases = Vec::new();
        let mut built = Built::default();
        let (mut records, mut checksums) = (Vec::new(), Vec::new());
        for (&(kind, mbid), row) in &documents {
            let id = id_of(&found, kind, mbid)?;
            scope.push(id);
            let of = kinds::of_item(kind).context("not a record kind")?;
            if let Some((table, _)) = kinds::table(of) {
                of_table.entry(table).or_default().push(id);
            }
            if kind == "release" {
                releases.push(id);
            }
            records.push(id);
            checksums.push(
                hashes
                    .get(&(of, mbid))
                    .copied()
                    .filter(|_| row.raw_bytes > 0),
            );
            self.record(&mut tx, &mut built, &found, (kind, id), row)
                .await
                .with_context(|| format!("{of} {mbid}"))?;
        }
        let mut websites: BTreeMap<(i32, &str, &str), bool> = BTreeMap::new();
        for (&(kind, mbid, _), link) in &links {
            let source = id_of(&found, kind, mbid)?;
            if link.target_kind == "url" {
                *websites
                    .entry((source, &link.r#type, &link.target_name))
                    .or_insert(true) &= link.ended;
            } else {
                let end = self.end(&mut tx, &found, (source, kind), link).await?;
                built.ends.push(end);
            }
        }
        for ((id, kind, url), ended) in websites {
            built
                .websites
                .row("websites", &[&id, &ended, &PROVIDER, &kind, &url]);
        }

        keep_tracks(&mut tx, self, &documents, &found, &releases).await?;
        let mut changed = HashSet::new();
        changed.extend(change(&mut tx, "items", "id", ITEM, "changed_at", &mut built.items).await?);
        for of in TYPES {
            let Some((table, columns)) = kinds::table(of) else {
                continue;
            };
            if let Some(mut out) = built.kinds.remove(table) {
                changed.extend(change(&mut tx, table, "item_id", columns, "", &mut out).await?);
            }
        }
        for (table, columns, out) in [
            ("titles", TITLES, &mut built.titles),
            (
                "descriptions",
                "item_id,language_id,provider,type,text",
                &mut built.descriptions,
            ),
            (
                "ratings",
                "item_id,votes,value,scale,provider,site",
                &mut built.ratings,
            ),
            (
                "item_genres",
                "item_id,genre_id,votes,position,provider",
                &mut built.genres,
            ),
            (
                "websites",
                "item_id,ended,provider,type,url",
                &mut built.websites,
            ),
        ] {
            changed.extend(replace(&mut tx, table, "item_id", columns, true, &scope, out).await?);
        }
        let works = of_table.remove("works").unwrap_or_default();
        changed.extend(
            replace(
                &mut tx,
                "work_attributes",
                "work_id",
                "work_id,position,type_id,value_id,value",
                false,
                &works,
                &mut built.attributes,
            )
            .await?,
        );
        for (table, columns, out) in [
            (
                "release_labels",
                "release_id,label_id,position,catalog_number",
                &mut built.labels,
            ),
            (
                "release_countries",
                "release_id,area_id,position,date",
                &mut built.countries,
            ),
        ] {
            changed.extend(
                replace(&mut tx, table, "release_id", columns, false, &releases, out).await?,
            );
        }
        let track_count = tracks.len();
        changed.extend(
            self.media(
                &mut tx,
                &found,
                &documents,
                tracks,
                &releases,
                &mut built.discs,
            )
            .await?,
        );
        let link_count = built.ends.len();
        let listed: HashSet<i32> = scope.iter().copied().collect();
        changed.extend(relationships(&mut tx, &listed, built.ends).await?);

        sqlx::query(
            "INSERT INTO musicbrainz_records(item_id,sequence,checksum)
             SELECT i,$2,c FROM unnest($1::int[],$3::bigint[]) w(i,c)
             ON CONFLICT (item_id) DO UPDATE
                 SET sequence=excluded.sequence,checksum=excluded.checksum",
        )
        .bind(&records)
        .bind(sequence)
        .bind(&checksums)
        .execute(&mut *tx)
        .await?;
        newer_releases(&mut tx, &scope).await?;
        let changed: Vec<i32> = changed.into_iter().collect();
        notify(&mut tx, &changed).await?;
        if let Some(packet) = packet {
            sqlx::query(
                "INSERT INTO musicbrainz_updates(sequence,snapshot,missing_kinds)
                 VALUES ($1,false,$2)
                 ON CONFLICT (sequence) DO UPDATE
                     SET applied_at=now(),missing_kinds=excluded.missing_kinds",
            )
            .bind(sequence)
            .bind((!packet.missing.is_empty()).then_some(packet.missing))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Counts {
            records: scope.len(),
            new,
            changed: changed.len(),
            tracks: track_count,
            links: link_count,
            ids: scope,
        })
    }

    /// The discs, disc IDs and tracks of the releases.
    async fn media(
        &mut self,
        conn: &mut PgConnection,
        found: &HashMap<Key, Found>,
        documents: &BTreeMap<Key, Item>,
        mut tracks: Vec<Track>,
        releases: &[i32],
        discs: &mut Out,
    ) -> Result<Vec<i32>> {
        const DISC: &str = "release_id,position,track_count,format_id,uuid,title";
        stage(conn, "discs", DISC, discs).await?;
        let mut changed: Vec<i32> = sqlx::query_scalar(
            "DELETE FROM discs o WHERE o.release_id=ANY($1) AND NOT EXISTS (
                 SELECT 1 FROM new_discs n WHERE n.release_id=o.release_id AND n.position=o.position)
             RETURNING o.release_id",
        )
        .bind(releases)
        .fetch_all(&mut *conn)
        .await?;
        for statement in [
            "UPDATE discs o SET track_count=n.track_count,format_id=n.format_id,uuid=n.uuid,
                 title=n.title
             FROM new_discs n WHERE o.release_id=n.release_id AND o.position=n.position
               AND ROW(o.track_count,o.format_id,o.uuid,o.title)
                   IS DISTINCT FROM ROW(n.track_count,n.format_id,n.uuid,n.title)
             RETURNING o.release_id",
            "INSERT INTO discs(release_id,position,track_count,format_id,uuid,title)
             SELECT release_id,position,track_count,format_id,uuid,title FROM new_discs n
             WHERE NOT EXISTS (SELECT 1 FROM discs o
                 WHERE o.release_id=n.release_id AND o.position=n.position)
             ORDER BY release_id,position RETURNING release_id",
        ] {
            changed.extend(
                sqlx::query_scalar::<_, i32>(statement)
                    .fetch_all(&mut *conn)
                    .await?,
            );
        }
        let held: Vec<(i32, i32, i16)> =
            sqlx::query_as("SELECT id,release_id,position FROM discs WHERE release_id=ANY($1)")
                .bind(releases)
                .fetch_all(&mut *conn)
                .await?;
        let numbers: HashMap<(i32, i32), i32> = held
            .iter()
            .map(|&(id, release, position)| ((release, i32::from(position)), id))
            .collect();
        let ids: Vec<i32> = held.iter().map(|d| d.0).collect();

        let mut out = Out::default();
        let mut listed = HashSet::new();
        for (&(kind, mbid), r) in documents {
            if kind != "release" {
                continue;
            }
            let release = id_of(found, kind, mbid)?;
            for (i, code) in r.disc_ids.iter().enumerate() {
                let medium = int(r.disc_media.get(i).copied().unwrap_or_default())?;
                let Some(&disc) = numbers.get(&(release, medium)) else {
                    continue;
                };
                if !listed.insert((disc, code)) {
                    continue;
                }
                let offsets = r
                    .disc_offsets
                    .get(i)
                    .into_iter()
                    .flatten()
                    .map(|&n| int(n))
                    .collect::<Result<Vec<_>>>()?;
                out.row(
                    "disc_ids",
                    &[
                        &disc,
                        &int(r.disc_sectors.get(i).copied().unwrap_or_default())?,
                        code,
                        &offsets,
                    ],
                );
            }
        }
        let discs_changed = replace(
            conn,
            "disc_ids",
            "disc_id",
            "disc_id,sectors,code,offsets",
            false,
            &ids,
            &mut out,
        )
        .await?;
        changed.extend(
            held.iter()
                .filter(|d| discs_changed.contains(&d.0))
                .map(|d| d.1),
        );

        // What a track shares with its recording is left out.
        let songs: Vec<i32> = tracks
            .iter()
            .map(|t| id_of(found, "song", t.recording))
            .collect::<Result<_>>()?;
        type Song = (i32, String, Option<i32>, Option<i32>);
        let songs: HashMap<i32, Song> = sqlx::query_as::<_, Song>(
            "SELECT i.id,i.title,s.artist_credit_id,s.length_ms FROM items i
             JOIN songs s ON s.item_id=i.id WHERE i.id=ANY($1)",
        )
        .bind(&songs)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|song| (song.0, song))
        .collect();
        tracks.sort_by_key(|t| (t.release, t.medium, t.position, t.id));
        let mut out = Out::default();
        let mut places = HashSet::new();
        for t in tracks {
            let release = id_of(found, "release", t.release)?;
            let disc = *numbers
                .get(&(release, int(t.medium)?))
                .with_context(|| format!("track {} is on no disc", t.id))?;
            let song = songs
                .get(&id_of(found, "song", t.recording)?)
                .context("missing recording")?;
            let part: i16 = match t.part.as_str() {
                "pregap" => 0,
                "track" => 1,
                "data" => 2,
                other => bail!("unknown track part {other}"),
            };
            let position = short(t.position as usize)?;
            if !places.insert((disc, part, position)) {
                continue;
            }
            let credit = self.credit(&credit_of(&t.credits, &t.credit_names, &t.credit_joins))?;
            let length = t.length.map(int).transpose()?;
            out.row(
                "tracks",
                &[
                    &release,
                    &disc,
                    &song.0,
                    &credit.filter(|c| Some(*c) != song.2),
                    &(length != song.3).then(|| length.unwrap_or(-1)),
                    &position,
                    &part,
                    &t.id,
                    &(t.number != t.position.to_string()).then_some(&t.number),
                    &(t.title != song.1).then_some(&t.title),
                ],
            );
        }
        changed.extend(
            replace(
                conn,
                "tracks",
                "release_id",
                TRACKS,
                false,
                releases,
                &mut out,
            )
            .await?,
        );
        Ok(changed)
    }
}

/// Tracks of other releases leave out what they share with a recording. Write
/// that out where the recording is about to change.
async fn keep_tracks(
    conn: &mut PgConnection,
    writer: &Writer,
    documents: &BTreeMap<Key, Item>,
    found: &HashMap<Key, Found>,
    releases: &[i32],
) -> Result<()> {
    let (mut ids, mut titles, mut lengths, mut credits) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (&(kind, mbid), r) in documents {
        if kind == "song" {
            ids.push(id_of(found, kind, mbid)?);
            titles.push(r.title.replace('\0', ""));
            lengths.push(r.length.map(int).transpose()?);
            credits.push(writer.credit(&credit_of(
                &r.credits,
                &r.credit_names,
                &r.credit_joins,
            ))?);
        }
    }
    sqlx::query(
        "UPDATE tracks t SET
             title=coalesce(t.title,CASE WHEN n.title<>i.title THEN i.title END),
             length_ms=coalesce(t.length_ms,
                 CASE WHEN n.length IS DISTINCT FROM s.length_ms THEN coalesce(s.length_ms,-1) END),
             artist_credit_id=coalesce(t.artist_credit_id,
                 CASE WHEN n.credit IS DISTINCT FROM s.artist_credit_id THEN s.artist_credit_id END)
         FROM unnest($1::int[],$2::text[],$3::int[],$4::int[]) n(id,title,length,credit)
         JOIN items i ON i.id=n.id JOIN songs s ON s.item_id=n.id
         WHERE t.song_id=n.id AND NOT t.release_id=ANY($5)
           AND (n.title<>i.title OR n.length IS DISTINCT FROM s.length_ms
                OR n.credit IS DISTINCT FROM s.artist_credit_id)",
    )
    .bind(ids)
    .bind(titles)
    .bind(lengths)
    .bind(credits)
    .bind(releases)
    .execute(conn)
    .await?;
    Ok(())
}

/// The artists credited on the albums and releases among these items.
async fn credited(conn: &mut PgConnection, ids: &[i32]) -> Result<Vec<i32>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT n.artist_id FROM artist_credit_names n WHERE n.artist_credit_id IN (
             SELECT artist_credit_id FROM albums WHERE item_id=ANY($1)
             UNION SELECT a.artist_credit_id FROM releases r JOIN albums a ON a.item_id=r.album_id
                 WHERE r.item_id=ANY($1))",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?)
}

/// Raise the newest date of the artists of these albums and editions. Going
/// through complete discographies for each packet would take minutes, so a date
/// that moves back is only noticed when a record is removed.
async fn newer_releases(conn: &mut PgConnection, ids: &[i32]) -> Result<()> {
    sqlx::query(
        "UPDATE artists a SET latest_release=x.latest FROM (
             SELECT n.artist_id,max(d.date COLLATE \"C\") AS latest FROM (
                 SELECT al.artist_credit_id AS credit,i.date FROM albums al
                   JOIN items i ON i.id=al.item_id WHERE al.item_id=ANY($1)
                 UNION ALL
                 SELECT al.artist_credit_id,i.date FROM releases r
                   JOIN albums al ON al.item_id=r.album_id
                   JOIN items i ON i.id=r.item_id WHERE r.item_id=ANY($1)
             ) d JOIN artist_credit_names n ON n.artist_credit_id=d.credit
             WHERE d.date<=to_char(now(),'YYYY-MM-DD')
               AND NOT EXISTS (SELECT 1 FROM items v WHERE v.id=n.artist_id AND v.uuid=$2::uuid)
             GROUP BY 1
         ) x WHERE a.item_id=x.artist_id
           AND (a.latest_release IS NULL OR a.latest_release COLLATE \"C\"<x.latest)",
    )
    .bind(ids)
    .bind(VARIOUS_ARTISTS)
    .execute(conn)
    .await?;
    Ok(())
}

/// The newest date, not in the future, of an album of each artist or of one of
/// its editions.
async fn latest_releases(conn: &mut PgConnection, artists: &[i32]) -> Result<()> {
    sqlx::query(
        "UPDATE artists a SET latest_release=x.latest FROM (
             SELECT w.id,max(d.date COLLATE \"C\") AS latest FROM unnest($1::int[]) w(id)
             LEFT JOIN LATERAL (
                 SELECT i.date FROM artist_credit_names n
                 JOIN albums al ON al.artist_credit_id=n.artist_credit_id
                 CROSS JOIN LATERAL (SELECT al.item_id UNION ALL
                     SELECT r.item_id FROM releases r WHERE r.album_id=al.item_id) m
                 JOIN items i ON i.id=m.item_id
                 WHERE n.artist_id=w.id AND i.date<=to_char(now(),'YYYY-MM-DD')
             ) d ON true
             WHERE NOT EXISTS (SELECT 1 FROM items v WHERE v.id=w.id AND v.uuid=$2::uuid)
             GROUP BY w.id
         ) x WHERE a.item_id=x.id AND a.latest_release IS DISTINCT FROM x.latest",
    )
    .bind(artists)
    .bind(VARIOUS_ARTISTS)
    .execute(conn)
    .await?;
    Ok(())
}

/// Tell media servers about the changed items that one of them can know.
async fn notify(tx: &mut Transaction<'_, Postgres>, ids: &[i32]) -> Result<()> {
    let known: Vec<i32> = sqlx::query_scalar(
        "SELECT c.id FROM unnest($1::int[]) c(id)
         WHERE EXISTS (SELECT 1 FROM sources s WHERE s.item_id=c.id)
            OR EXISTS (SELECT 1 FROM external_ids e WHERE e.item_id=c.id)
            OR EXISTS (SELECT 1 FROM lookups l WHERE l.item_id=c.id)",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    if !known.is_empty() {
        crate::items::changed_many(tx, &known).await?;
    }
    Ok(())
}

/// Remove records that a full export no longer has. Each stays as a name, for
/// whatever still points at it, without anything that MusicBrainz said.
pub(super) async fn remove(conn: &mut PgConnection, ids: &[i32]) -> Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::raw_sql("SET LOCAL enable_seqscan=off")
        .execute(&mut *tx)
        .await?;
    let artists = credited(&mut tx, ids).await?;
    for statement in [
        // Tracks must not lose what they took from their recordings.
        "UPDATE tracks t SET length_ms=coalesce(t.length_ms,coalesce(s.length_ms,-1)),
             artist_credit_id=coalesce(t.artist_credit_id,s.artist_credit_id)
         FROM songs s WHERE s.item_id=ANY($1) AND t.song_id=s.item_id",
        "DELETE FROM tracks WHERE release_id=ANY($1)",
        "DELETE FROM discs WHERE release_id=ANY($1)",
        "DELETE FROM release_labels WHERE release_id=ANY($1)",
        "DELETE FROM release_countries WHERE release_id=ANY($1)",
        "DELETE FROM work_attributes WHERE work_id=ANY($1)",
        "DELETE FROM titles WHERE item_id=ANY($1) AND provider='musicbrainz'",
        "DELETE FROM descriptions WHERE item_id=ANY($1) AND provider='musicbrainz'",
        "DELETE FROM ratings WHERE item_id=ANY($1) AND provider='musicbrainz'",
        "DELETE FROM item_genres WHERE item_id=ANY($1) AND provider='musicbrainz'",
        "DELETE FROM websites WHERE item_id=ANY($1) AND provider='musicbrainz'",
        "DELETE FROM musicbrainz_records WHERE item_id=ANY($1)",
        // An item that another provider knows keeps what it shows.
        "UPDATE items i SET sort_title=NULL,disambiguation=NULL,date=NULL,rating=NULL,votes=NULL,
             changed_at=now()
         WHERE id=ANY($1) AND NOT EXISTS (SELECT 1 FROM external_ids e WHERE e.item_id=i.id)",
    ] {
        sqlx::query(statement).bind(ids).execute(&mut *tx).await?;
    }
    for of in TYPES {
        let Some((table, columns)) = kinds::table(of) else {
            continue;
        };
        let empty = vec!["DEFAULT"; columns.split(',').count()].join(",");
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {table} SET ({columns})=ROW({empty}) WHERE item_id=ANY($1)"
        )))
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    }
    relationships(&mut tx, &ids.iter().copied().collect(), Vec::new()).await?;
    latest_releases(&mut tx, &artists).await?;
    notify(&mut tx, ids).await?;
    tx.commit().await?;
    Ok(())
}
