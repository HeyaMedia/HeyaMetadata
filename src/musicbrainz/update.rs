//! Apply hourly packets to the `mb` tables, one transaction for each. The rows
//! of the documents are built as for the load and written over whole records:
//! their names, details, tracks and relationships are replaced.
//!
//! The feed names no deleted or merged records. Those stay until a full
//! snapshot is reconciled.
use super::{
    RECHECK_PACKETS, archive,
    load::{
        Item, Known, LINK_STAGING, Link, MERGE, Named, Out, Refs, Track, copy, credit_hash,
        credit_of, item, item_refs, link_row, track_rows,
    },
    pg::{KINDS, kind_id},
    source::Source,
    stream::Rows,
};
use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};
use uuid::Uuid;

/// What a distinct credit says, in one value.
const CREDIT_HASH: &str = "sha256(convert_to(string_agg(format('%s:%s:%s:%s:%s;',artist,
    octet_length(name),name,octet_length(coalesce(join_phrase,'')),coalesce(join_phrase,'')),
    '' ORDER BY position),'UTF8'))";

pub(super) struct State {
    pub kinds: Vec<String>,
    /// The newest packet that a full copy covers.
    pub snapshot: i64,
    /// The newest packet that is in.
    pub sequence: i64,
}

/// Where the tables stand, once the load has finished.
pub(super) async fn state(conn: &mut PgConnection) -> Result<State> {
    let loaded: bool = sqlx::query_scalar(
        "SELECT to_regclass('mb.load_winner') IS NULL AND to_regclass('mb.link_b') IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    let found: Option<(Vec<String>, Option<i32>, i32)> = sqlx::query_as(
        "SELECT kinds,(SELECT max(sequence) FROM mb.update WHERE snapshot),sequence
         FROM mb.update WHERE kinds IS NOT NULL ORDER BY sequence DESC LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let (mut kinds, snapshot, sequence) = found
        .filter(|_| loaded)
        .context("load MusicBrainz with `musicbrainz load-postgres` first")?;
    // Recordings before releases, which carry shorter copies of them.
    kinds.sort();
    Ok(State {
        kinds,
        snapshot: snapshot.unwrap_or(sequence).into(),
        sequence: sequence.into(),
    })
}

/// The numbered lookup values, and the hashes of credits that are new since
/// the last run.
pub(super) async fn prepare(conn: &mut PgConnection) -> Result<Known> {
    fill_hashes(conn).await?;
    Known::load(conn).await
}

async fn fill_hashes(conn: &mut PgConnection) -> Result<()> {
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO mb.credit_hash(credit,hash)
         SELECT credit,{CREDIT_HASH} FROM mb.credit_artist
         WHERE credit>(SELECT coalesce(max(credit),0) FROM mb.credit_hash) GROUP BY credit"
    )))
    .execute(conn)
    .await?;
    Ok(())
}

/// Fetch and apply packet `n`. False when the feed does not have it yet.
pub(super) async fn packet(
    conn: &mut PgConnection,
    src: &Source,
    known: &mut Known,
    state: &State,
    n: i64,
    head: Option<i64>,
) -> Result<bool> {
    ensure!(
        n <= state.sequence + 1,
        "expected packet {}",
        state.sequence + 1
    );
    let kinds = if n <= state.sequence {
        let missing: Option<Option<Vec<String>>> =
            sqlx::query_scalar("SELECT missing FROM mb.update WHERE sequence=$1")
                .bind(i32::try_from(n)?)
                .fetch_optional(&mut *conn)
                .await?;
        let missing = missing.flatten().unwrap_or_default();
        if missing.is_empty() {
            if head.is_none() {
                eprintln!("Packet {n} already covered");
            }
            return Ok(true);
        }
        missing
    } else {
        state.kinds.clone()
    };
    let started = Instant::now();
    let mut rows = Rows::default();
    let mut hashes = Vec::new();
    let mut kinded = HashMap::new();
    let mut missing = Vec::new();
    for kind in &kinds {
        let Some(path) = src
            .packet(n, kind)
            .await
            .with_context(|| format!("packet {n} {kind}"))?
        else {
            // MetaBrainz omits unchanged types. Missing signatures, network
            // errors and other HTTP statuses have already failed above.
            missing.push(kind.clone());
            continue;
        };
        let held = hashes.len();
        (rows, hashes) = archive::encode(&path, kind, n, rows, hashes)
            .await
            .with_context(|| format!("packet {n} {kind}"))?;
        let number = kind_id(kind)?;
        kinded.extend(
            hashes[held..]
                .iter()
                .map(|&(id, hash)| ((number, id), hash)),
        );
        tokio::fs::remove_file(path).await?;
    }
    if missing.len() == kinds.len() {
        if n <= state.sequence {
            return Ok(true);
        }
        if head.is_some_and(|last| last - n < RECHECK_PACKETS) {
            eprintln!("Waiting for signed data for packet {n}");
            return Ok(false);
        }
        // Every hour changes recordings. When no later packet has any, the
        // feed is behind. Otherwise this one was skipped: its records come
        // with their next change, or with the next full export.
        let last = head.unwrap_or(n).min(n + 48);
        for later in n + 1..=last {
            if let Some(path) = src.packet(later, "recording").await? {
                tokio::fs::remove_file(path).await?;
                sqlx::query(
                    "INSERT INTO mb.update(sequence,snapshot,kinds,missing) VALUES ($1,false,$2,$2)",
                )
                .bind(i32::try_from(n)?)
                .bind(&state.kinds)
                .execute(&mut *conn)
                .await?;
                eprintln!("Packet {n} was skipped by the feed, noted as a gap");
                return Ok(true);
            }
        }
        eprintln!("The feed is behind · waiting for packet {n}, newest number {last}");
        return Ok(false);
    }
    let note = Some((&state.kinds[..], &missing[..]));
    let count = apply(conn, known, n, rows, &kinded, note)
        .await
        .with_context(|| format!("apply packet {n}"))?;
    eprintln!(
        "Packet {n} · {} records ({} new) · {} tracks · {} links · {} files absent · {:.1} s",
        count.records,
        count.new,
        count.tracks,
        count.links,
        missing.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(true)
}

pub(super) struct Counts {
    pub records: usize,
    pub new: usize,
    pub tracks: usize,
    pub links: usize,
    /// The numbers of the records written.
    pub ids: Vec<i32>,
}

fn parse<T: DeserializeOwned>(rows: &[u8]) -> Result<Vec<T>> {
    rows.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| Ok(serde_json::from_slice(line)?))
        .collect()
}

/// Copy the rows of the tables that `prefixes` name, in that order.
async fn flush_first(conn: &mut PgConnection, out: &mut Out, prefixes: &[&str]) -> Result<()> {
    for prefix in prefixes {
        let Some(into) = out.0.keys().find(|k| k.starts_with(prefix)).copied() else {
            continue;
        };
        if let Some(rows) = out.0.remove(into) {
            copy(conn, into, &rows).await?;
        }
    }
    Ok(())
}

/// Copy the rows meant for `table` into `into` instead.
async fn divert(conn: &mut PgConnection, out: &mut Out, table: &str, into: &str) -> Result<()> {
    let Some(key) = out.0.keys().find(|k| k.starts_with(table)).copied() else {
        return Ok(());
    };
    if let Some(rows) = out.0.remove(key) {
        copy(conn, &key.replacen(table, into, 1), &rows).await?;
    }
    Ok(())
}

const LOOKUPS: [&str; 5] = [
    "mb.term(",
    "mb.genre(",
    "mb.link_type(",
    "mb.credit(",
    "mb.credit_artist(",
];

/// Write out what tracks take from their recordings, where that is about to
/// change. Releases in the packet get new tracks anyway.
const KEEP_TRACKS: &str = "UPDATE mb.track t SET
    title=coalesce(t.title,CASE WHEN n.title IS DISTINCT FROM i.title THEN i.title END),
    length=coalesce(t.length,CASE WHEN nr.length IS DISTINCT FROM r.length THEN coalesce(r.length,-1) END),
    credit=coalesce(t.credit,CASE WHEN n.credit IS DISTINCT FROM i.credit THEN coalesce(i.credit,0) END)
FROM upd_item n
JOIN mb.item i ON i.id=n.id
LEFT JOIN mb.recording r ON r.id=n.id
LEFT JOIN upd_recording nr ON nr.id=n.id
WHERE n.kind=7 AND t.recording=n.id AND NOT t.release=ANY($1)
  AND (n.title IS DISTINCT FROM i.title OR n.credit IS DISTINCT FROM i.credit
       OR nr.length IS DISTINCT FROM r.length)";

const FORGET: [&str; 19] = [
    "DELETE FROM mb.release_group WHERE id=ANY($1)",
    "DELETE FROM mb.item_hash WHERE item=ANY($1)",
    "DELETE FROM mb.medium WHERE release=ANY($1)",
    "DELETE FROM mb.disc WHERE release=ANY($1)",
    "DELETE FROM mb.release_event WHERE release=ANY($1)",
    "DELETE FROM mb.release_label WHERE release=ANY($1)",
    "DELETE FROM mb.release WHERE id=ANY($1)",
    "DELETE FROM mb.note WHERE item=ANY($1)",
    "DELETE FROM mb.alias WHERE item=ANY($1)",
    "DELETE FROM mb.item_genre WHERE item=ANY($1)",
    "DELETE FROM mb.artist WHERE id=ANY($1)",
    "DELETE FROM mb.label WHERE id=ANY($1)",
    "DELETE FROM mb.area WHERE id=ANY($1)",
    "DELETE FROM mb.place WHERE id=ANY($1)",
    "DELETE FROM mb.event WHERE id=ANY($1)",
    "DELETE FROM mb.instrument WHERE id=ANY($1)",
    "DELETE FROM mb.work WHERE id=ANY($1)",
    "DELETE FROM mb.work_attribute WHERE work=ANY($1)",
    "DELETE FROM mb.recording WHERE id=ANY($1)",
];

/// Write the records of `rows` as they are at packet `n`, in one transaction.
/// `packet` notes an hourly packet as applied, with the held kinds and the
/// absent ones. `hashes` are those of the documents, by kind and ID.
pub(super) async fn apply(
    conn: &mut PgConnection,
    known: &mut Known,
    n: i64,
    rows: Rows,
    hashes: &HashMap<(i16, Uuid), i64>,
    packet: Option<(&[String], &[String])>,
) -> Result<Counts> {
    let sequence = i32::try_from(n)?;
    // One document for each record. The copy of a recording inside a release
    // has no size of its own and gives way to the record's own document.
    let mut documents: HashMap<(i16, Uuid), Item> = HashMap::new();
    for mut row in parse::<Item>(&rows.items)? {
        row.sequence = u64::try_from(n)?;
        let key = (kind_id(&row.kind)?, row.mbid);
        if row.raw_bytes > 0 || !documents.contains_key(&key) {
            documents.insert(key, row);
        }
    }

    let mut tx = conn.begin().await?;
    sqlx::raw_sql("SET LOCAL work_mem='256MB'; SET LOCAL enable_seqscan=off")
        .execute(&mut *tx)
        .await?;
    let (kinds, mbids): (Vec<i16>, Vec<Uuid>) = documents.keys().copied().unzip();
    let held: HashMap<(i16, Uuid), i32> = sqlx::query_as::<_, (i16, Uuid, i32)>(
        "SELECT i.kind,i.mbid,i.sequence FROM unnest($1::int2[],$2::uuid[]) r(kind,mbid)
         JOIN mb.item i ON i.mbid=r.mbid AND i.kind=r.kind WHERE i.sequence IS NOT NULL",
    )
    .bind(&kinds)
    .bind(&mbids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(kind, mbid, sequence)| ((kind, mbid), sequence))
    .collect();
    // A late file must not undo a newer packet, nor a short copy a record.
    let recording = kind_id("recording")?;
    documents.retain(|key, row| {
        held.get(key)
            .is_none_or(|&at| at <= sequence && !(key.0 == recording && row.raw_bytes == 0))
    });
    let new = documents.keys().filter(|k| !held.contains_key(k)).count();

    let release = kind_id("release")?;
    let mut seen = HashSet::new();
    let tracks: Vec<Track> = parse::<Track>(&rows.tracks)?
        .into_iter()
        .filter(|t| documents.contains_key(&(release, t.release)) && seen.insert((t.release, t.id)))
        .collect();
    let mut links: HashMap<(i16, Uuid, u32), Link> = HashMap::new();
    for row in parse::<Link>(&rows.links)? {
        let source = (kind_id(&row.source_kind)?, row.source);
        if documents.contains_key(&source) {
            links.insert((source.0, source.1, row.ord), row);
        }
    }

    // Number everything that the rows name.
    let mut refs = Refs::default();
    for (&(kind, mbid), row) in &documents {
        refs.add(kind, mbid, &row.title);
        item_refs(&mut refs, row)?;
    }
    for t in &tracks {
        refs.named("recording", t.recording, &t.title)?;
        refs.credit(&credit_of(&t.credits, &t.credit_names, &t.credit_joins))?;
    }
    for l in links.values() {
        refs.add(kind_id(&l.target_kind)?, l.target, &l.target_name);
    }
    let (mut found, _) = refs.resolve(&mut tx).await?;
    // Printed names are left out where they equal the title as it will be.
    for (key, row) in &documents {
        if let Some(held) = found.0.get_mut(key) {
            held.1 = row.title.replace('\0', "");
        }
    }

    // Find the credits that we already have.
    let mut credits: HashMap<Uuid, Vec<Named>> = HashMap::new();
    for credit in documents
        .values()
        .map(|r| credit_of(&r.credits, &r.credit_names, &r.credit_joins))
        .chain(
            tracks
                .iter()
                .map(|t| credit_of(&t.credits, &t.credit_names, &t.credit_joins)),
        )
        .filter(|credit| !credit.is_empty())
    {
        credits.insert(credit_hash(&credit)?, credit);
    }
    let wanted: Vec<Uuid> = credits.keys().copied().collect();
    let (mut numbers, mut positions, mut artists, mut names, mut joins) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (number, hash) in wanted.iter().enumerate() {
        for (position, part) in credits[hash].iter().enumerate() {
            numbers.push(i32::try_from(number)?);
            positions.push(i16::try_from(position)?);
            artists.push(found.id("artist", part.artist)?);
            names.push(part.name.replace('\0', ""));
            joins.push(part.join.replace('\0', ""));
        }
    }
    let existing: Vec<(i32, i32)> = sqlx::query_as(AssertSqlSafe(format!(
        "WITH want AS (
             SELECT n,{CREDIT_HASH} AS hash
             FROM unnest($1::int4[],$2::int2[],$3::int4[],$4::text[],$5::text[])
                  w(n,position,artist,name,join_phrase) GROUP BY n)
         SELECT want.n,min(h.credit) FROM want JOIN mb.credit_hash h USING (hash) GROUP BY want.n"
    )))
    .bind(&numbers)
    .bind(&positions)
    .bind(&artists)
    .bind(&names)
    .bind(&joins)
    .fetch_all(&mut *tx)
    .await?;
    known.credits = existing
        .into_iter()
        .filter_map(|(number, id)| Some((*wanted.get(usize::try_from(number).ok()?)?, id)))
        .collect();
    known.last_credit = sqlx::query_scalar("SELECT coalesce(max(id),0) FROM mb.credit")
        .fetch_one(&mut *tx)
        .await?;

    // The rows of the records.
    let mut out = Out::default();
    let (mut changed, mut releases) = (Vec::new(), Vec::new());
    let (mut hashed, mut values) = (Vec::new(), Vec::new());
    for ((kind, mbid), row) in documents {
        let id = found.get(kind, mbid)?.0;
        changed.push(id);
        if kind == release {
            releases.push(id);
        }
        if let Some(&hash) = hashes.get(&(kind, mbid))
            && row.raw_bytes > 0
        {
            hashed.push(id);
            values.push(hash);
        }
        let name = KINDS.get(usize::try_from(kind)?).context("unknown kind")?;
        item(known, &mut out, &found, name, id, row).with_context(|| format!("{name} {mbid}"))?;
    }
    // Only the load keeps its own index of credits.
    out.0.retain(|into, _| !into.starts_with("mb.load_credit("));
    sqlx::raw_sql(
        "CREATE TEMP TABLE upd_item (LIKE mb.item) ON COMMIT DROP;
         CREATE TEMP TABLE upd_recording (LIKE mb.recording) ON COMMIT DROP;
         CREATE TEMP TABLE upd_touched (id integer) ON COMMIT DROP;
         CREATE TEMP TABLE upd_match (m integer, l integer, name_a text, name_b text) ON COMMIT DROP",
    )
    .execute(&mut *tx)
    .await?;
    divert(&mut tx, &mut out, "mb.item(", "upd_item(").await?;
    divert(&mut tx, &mut out, "mb.recording(", "upd_recording(").await?;
    flush_first(&mut tx, &mut out, &LOOKUPS).await?;
    sqlx::raw_sql("ANALYZE upd_item; ANALYZE upd_recording")
        .execute(&mut *tx)
        .await?;

    sqlx::query(KEEP_TRACKS)
        .bind(&releases)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM mb.track WHERE release=ANY($1)")
        .bind(&releases)
        .execute(&mut *tx)
        .await?;
    for statement in FORGET {
        sqlx::query(statement)
            .bind(&changed)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::raw_sql(
        "UPDATE mb.item i SET sequence=n.sequence,credit=n.credit,raw_bytes=n.raw_bytes,
             votes=n.votes,rating=n.rating,type=n.type,country=n.country,title=n.title,
             sort_name=n.sort_name,disambiguation=n.disambiguation,name_key=n.name_key
         FROM upd_item n WHERE i.id=n.id;
         INSERT INTO mb.recording SELECT * FROM upd_recording",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO mb.item_hash(item,hash) SELECT * FROM unnest($1::int4[],$2::int8[])")
        .bind(&hashed)
        .bind(&values)
        .execute(&mut *tx)
        .await?;
    flush_first(&mut tx, &mut out, &["mb.release("]).await?;
    out.flush(&mut tx).await?;

    // Tracks leave out what they share with the recordings written above.
    let tracks: Vec<(i32, Track)> = tracks
        .into_iter()
        .map(|t| Ok((found.id("release", t.release)?, t)))
        .collect::<Result<_>>()?;
    let track_count = tracks.len();
    let mut out = Out::default();
    track_rows(&mut tx, known, &mut out, &found, tracks).await?;
    out.0.retain(|into, _| !into.starts_with("mb.load_credit("));
    flush_first(&mut tx, &mut out, &LOOKUPS).await?;
    out.flush(&mut tx).await?;

    let link_count = links.len();
    relationships(&mut tx, known, &found, &changed, links).await?;

    sqlx::raw_sql(
        "INSERT INTO mb.changed(kind,mbid,sequence) SELECT kind,mbid,sequence FROM upd_item
         ON CONFLICT (kind,mbid) DO UPDATE SET sequence=excluded.sequence",
    )
    .execute(&mut *tx)
    .await?;
    fill_hashes(&mut tx).await?;
    if let Some((kinds, missing)) = packet {
        sqlx::query(
            "INSERT INTO mb.update(sequence,snapshot,kinds,missing) VALUES ($1,false,$2,$3)
             ON CONFLICT (sequence) DO UPDATE SET applied_at=now(),missing=excluded.missing",
        )
        .bind(sequence)
        .bind(kinds)
        .bind((!missing.is_empty()).then_some(missing))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Counts {
        records: changed.len(),
        new,
        tracks: track_count,
        links: link_count,
        ids: changed,
    })
}

/// Replace what the changed records list. A relationship is one row for both
/// ends: take it off their lists, put back what they list now, and remove the
/// rows that neither end lists any more.
async fn relationships(
    conn: &mut PgConnection,
    known: &mut Known,
    found: &super::load::Found,
    changed: &[i32],
    links: HashMap<(i16, Uuid, u32), Link>,
) -> Result<()> {
    unlist(conn, changed).await?;
    let mut out = Out::default();
    for ((kind, mbid, _), link) in links {
        let target = kind_id(&link.target_kind)?;
        let source = found.get(kind, mbid)?.0;
        link_row(known, &mut out, found, (source, kind), target, link)?;
    }
    sqlx::raw_sql(LINK_STAGING).execute(&mut *conn).await?;
    out.flush(conn).await?;
    // Pair the two ends, as the load does.
    sqlx::raw_sql(MERGE[0]).execute(&mut *conn).await?;
    sqlx::raw_sql(MERGE[1]).execute(&mut *conn).await?;
    sqlx::raw_sql("ANALYZE mb.load_merged")
        .execute(&mut *conn)
        .await?;
    // A row that the other end still lists is the same relationship when all
    // but the printed names agree.
    sqlx::query(
        "INSERT INTO upd_match
         WITH held AS (
             SELECT id,a,b,type,ord_a,ord_b FROM mb.link WHERE a=ANY($1)
             UNION SELECT id,a,b,type,ord_a,ord_b FROM mb.link WHERE b=ANY($1)
         ), pair AS (
             SELECT m.id AS m,l.id AS l,
                 CASE WHEN m.ord_b IS NOT NULL THEN m.name_a ELSE d.name_a END AS name_a,
                 CASE WHEN m.ord_a IS NOT NULL THEN m.name_b ELSE d.name_b END AS name_b
             FROM mb.load_merged m
             JOIN held l ON l.a=m.a AND l.b=m.b AND l.type=m.type
             LEFT JOIN mb.link_detail d ON d.link=l.id
             WHERE (m.ord_a IS NULL OR l.ord_a IS NULL) AND (m.ord_b IS NULL OR l.ord_b IS NULL)
               AND coalesce(d.ended,false)=m.ended
               AND ROW(d.ordering_key,d.begin_date,d.end_date,d.attributes,d.value_names,d.value_texts,
                       d.credit_names,d.credit_texts,d.credit_a,d.credit_b)
                   IS NOT DISTINCT FROM
                   ROW(m.ordering_key,m.begin_date,m.end_date,m.attributes,m.value_names,m.value_texts,
                       m.credit_names,m.credit_texts,m.credit_a,m.credit_b)
         )
         SELECT DISTINCT ON (l) m,l,name_a,name_b
         FROM (SELECT DISTINCT ON (m) * FROM pair ORDER BY m,l) one ORDER BY l,m",
    )
    .bind(changed)
    .execute(&mut *conn)
    .await?;
    sqlx::raw_sql(
        "ANALYZE upd_match;
         UPDATE mb.link l SET ord_a=coalesce(m.ord_a,l.ord_a),ord_b=coalesce(m.ord_b,l.ord_b)
         FROM upd_match x JOIN mb.load_merged m ON m.id=x.m WHERE l.id=x.l;
         DELETE FROM mb.link_detail WHERE link IN (SELECT l FROM upd_match);
         INSERT INTO mb.link_detail(link,ordering_key,ended,begin_date,end_date,attributes,value_names,
             value_texts,credit_names,credit_texts,credit_a,credit_b,name_a,name_b)
         SELECT x.l,m.ordering_key,m.ended,m.begin_date,m.end_date,m.attributes,m.value_names,
             m.value_texts,m.credit_names,m.credit_texts,m.credit_a,m.credit_b,x.name_a,x.name_b
         FROM upd_match x JOIN mb.load_merged m ON m.id=x.m
         WHERE m.ended OR num_nonnulls(m.ordering_key,m.begin_date,m.end_date,m.attributes,m.value_names,
             m.value_texts,m.credit_names,m.credit_texts,m.credit_a,m.credit_b,x.name_a,x.name_b)>0",
    )
    .execute(&mut *conn)
    .await?;
    let base: i32 = sqlx::query_scalar("SELECT coalesce(max(id),0) FROM mb.link")
        .fetch_one(&mut *conn)
        .await?;
    for statement in [
        "INSERT INTO mb.link(id,a,b,ord_a,ord_b,type)
         SELECT $1+m.id,m.a,m.b,m.ord_a,m.ord_b,m.type FROM mb.load_merged m
         WHERE NOT EXISTS (SELECT 1 FROM upd_match x WHERE x.m=m.id)",
        "INSERT INTO mb.link_detail(link,ordering_key,ended,begin_date,end_date,attributes,value_names,
             value_texts,credit_names,credit_texts,credit_a,credit_b,name_a,name_b)
         SELECT $1+m.id,m.ordering_key,m.ended,m.begin_date,m.end_date,m.attributes,m.value_names,
             m.value_texts,m.credit_names,m.credit_texts,m.credit_a,m.credit_b,m.name_a,m.name_b
         FROM mb.load_merged m
         WHERE NOT EXISTS (SELECT 1 FROM upd_match x WHERE x.m=m.id)
           AND (m.ended OR num_nonnulls(m.ordering_key,m.begin_date,m.end_date,m.attributes,
               m.value_names,m.value_texts,m.credit_names,m.credit_texts,m.credit_a,m.credit_b,
               m.name_a,m.name_b)>0)",
    ] {
        sqlx::query(statement)
            .bind(base)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::raw_sql(DROP_UNLISTED).execute(&mut *conn).await?;
    sqlx::raw_sql("DROP TABLE mb.load_merged")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Take every relationship off the lists of these records, and remember which
/// in `upd_touched`.
async fn unlist(conn: &mut PgConnection, records: &[i32]) -> Result<()> {
    for statement in [
        "WITH u AS (UPDATE mb.link SET ord_a=NULL WHERE a=ANY($1) AND ord_a IS NOT NULL RETURNING id)
         INSERT INTO upd_touched SELECT id FROM u",
        "WITH u AS (UPDATE mb.link SET ord_b=NULL WHERE b=ANY($1) AND ord_b IS NOT NULL RETURNING id)
         INSERT INTO upd_touched SELECT id FROM u",
    ] {
        sqlx::query(statement)
            .bind(records)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Remove the relationships taken off that neither end lists any more.
const DROP_UNLISTED: &str = "
DELETE FROM mb.link_detail d USING mb.link l,upd_touched t
    WHERE d.link=l.id AND l.id=t.id AND l.ord_a IS NULL AND l.ord_b IS NULL;
DELETE FROM mb.link l USING upd_touched t
    WHERE l.id=t.id AND l.ord_a IS NULL AND l.ord_b IS NULL";

/// Remove records that a full export no longer has, as of packet `n`. Each
/// stays as a referenced name, for whatever still points at it.
pub(super) async fn remove(conn: &mut PgConnection, records: &[i32], n: i64) -> Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(
        "SET LOCAL enable_seqscan=off;
         CREATE TEMP TABLE upd_touched (id integer) ON COMMIT DROP",
    )
    .execute(&mut *tx)
    .await?;
    for statement in [
        // Tracks must not lose what they took from their recordings.
        "UPDATE mb.track t SET length=coalesce(t.length,coalesce(r.length,-1)),
             credit=coalesce(t.credit,coalesce(i.credit,0))
         FROM mb.item i LEFT JOIN mb.recording r ON r.id=i.id
         WHERE i.id=ANY($1) AND i.kind=7 AND t.recording=i.id",
        "DELETE FROM mb.track WHERE release=ANY($1)",
    ]
    .into_iter()
    .chain(FORGET)
    {
        sqlx::query(statement)
            .bind(records)
            .execute(&mut *tx)
            .await?;
    }
    unlist(&mut tx, records).await?;
    sqlx::raw_sql(DROP_UNLISTED).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE mb.item SET sequence=NULL,credit=NULL,raw_bytes=NULL,votes=NULL,rating=NULL,
             type=NULL,country=NULL,sort_name=NULL,disambiguation=NULL,name_key=NULL
         WHERE id=ANY($1)",
    )
    .bind(records)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO mb.changed(kind,mbid,sequence) SELECT kind,mbid,$2 FROM mb.item WHERE id=ANY($1)
         ON CONFLICT (kind,mbid) DO UPDATE SET sequence=excluded.sequence",
    )
    .bind(records)
    .bind(i32::try_from(n)?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Records that updates have changed, for the change feed: each is handed out
/// once. The caller keeps those that have a Heya entity.
#[allow(dead_code)] // The change feed does not read it yet.
pub(crate) async fn take_changed(pool: &PgPool, limit: i64) -> Result<Vec<(String, Uuid)>> {
    let taken: Vec<(String, Uuid)> = sqlx::query_as(
        "WITH taken AS (
             DELETE FROM mb.changed WHERE (kind,mbid) IN
                 (SELECT kind,mbid FROM mb.changed ORDER BY kind,mbid LIMIT $1 FOR UPDATE SKIP LOCKED)
             RETURNING kind,mbid)
         SELECT k.name,t.mbid FROM taken t JOIN mb.kind k ON k.id=t.kind",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(taken)
}
