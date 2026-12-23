//! The one way to read MusicBrainz: the `mb` tables. Rows are fetched in the
//! shape that `record` turns into documents of the MusicBrainz JSON API.
//! A round trip costs more than the query, so one statement brings a whole
//! set of records, and reads that need nothing of each other run together.
use super::record::{self, Link, Track};
use anyhow::{Context, Result};
use heya_metadata_api::{ArtistRole, CreditPage, PerformedWork, RecordingCredits};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// `mb.kind`, by number.
pub(super) const KINDS: [&str; 15] = [
    "",
    "area",
    "artist",
    "event",
    "instrument",
    "label",
    "place",
    "recording",
    "release",
    "release-group",
    "series",
    "work",
    "url",
    "genre",
    "mood",
];

pub(super) fn kind_id(name: &str) -> Result<i16> {
    KINDS
        .iter()
        .position(|k| *k == name)
        .and_then(|n| i16::try_from(n).ok())
        .with_context(|| format!("unknown kind {name}"))
}

/// `mb.term.family`.
pub(super) mod family {
    pub const TYPE: i16 = 1;
    pub const GENDER: i16 = 2;
    pub const STATUS: i16 = 3;
    pub const PACKAGING: i16 = 4;
    pub const PRIMARY: i16 = 5;
    pub const SECONDARY: i16 = 6;
    pub const FORMAT: i16 = 7;
    pub const COUNTRY: i16 = 8;
    pub const LANGUAGE: i16 = 9;
    pub const SCRIPT: i16 = 10;
    pub const QUALITY: i16 = 11;
    pub const LOCALE: i16 = 12;
    pub const ALIAS_TYPE: i16 = 13;
    pub const ATTRIBUTE: i16 = 14;
    pub const WORK_ATTRIBUTE: i16 = 15;
}

/// What a ClickHouse row holds where a value is absent.
fn blank_row() -> Map<String, Value> {
    let mut row = Map::new();
    let mut fill = |names: &str, value: Value| {
        for name in names.split_whitespace() {
            row.insert(name.into(), value.clone());
        }
    };
    fill(
        "title sort_name annotation disambiguation date type type_id country begin end area_name
         begin_area_name end_area_name gender gender_id address setlist time about primary_type
         primary_type_id asin packaging packaging_id status status_id quality language script",
        "".into(),
    );
    fill(
        "rating area begin_area end_area label_code latitude longitude barcode length album_group",
        Value::Null,
    );
    fill(
        "ended cancelled video cover_artwork cover_front cover_back cover_darkened",
        false.into(),
    );
    fill("votes cover_count", 0.into());
    fill(
        "credits credit_names credit_joins alias_names alias_sorts alias_locales alias_types
         alias_type_ids alias_primary alias_begins alias_ends alias_ended genre_names genre_ids
         genre_counts genre_notes tag_names tag_counts ipis isnis iso1 iso2 iso3 secondary_types
         secondary_type_ids event_dates event_areas event_area_names label_ids label_names
         catalog_numbers medium_ids medium_positions medium_titles medium_formats medium_format_ids
         medium_counts medium_offsets disc_media disc_ids disc_sectors disc_offsets isrcs iswcs
         languages attribute_types attribute_type_ids attribute_values attribute_value_ids",
        json!([]),
    );
    row
}

const NIL: &str = "'00000000-0000-0000-0000-000000000000'";

/// A list of one column over the rows of a subquery.
fn list(value: &str, from: &str, order: &str) -> String {
    format!("(SELECT jsonb_agg({value} ORDER BY {order}) FROM {from})")
}

fn pairs(fields: &[(&str, String)]) -> String {
    // A call takes at most 100 arguments.
    fields
        .chunks(40)
        .map(|chunk| {
            let args: Vec<String> = chunk.iter().map(|(k, v)| format!("'{k}',{v}")).collect();
            format!("jsonb_build_object({})", args.join(","))
        })
        .collect::<Vec<_>>()
        .join("||")
}

fn term(column: &str, field: &str) -> String {
    format!("(SELECT t.{field} FROM mb.term t WHERE t.id={column})")
}

fn credit_lists(credit: &str) -> [(&'static str, String); 3] {
    let from =
        format!("mb.credit_artist c JOIN mb.item a ON a.id=c.artist WHERE c.credit={credit}");
    [
        ("credits", list("a.mbid", &from, "c.position")),
        ("credit_names", list("c.name", &from, "c.position")),
        (
            "credit_joins",
            list("coalesce(c.join_phrase,'')", &from, "c.position"),
        ),
    ]
}

/// An area and the name printed for it.
fn area(field: &'static str, name: &'static str, column: &str) -> [(&'static str, String); 2] {
    [
        (
            field,
            format!("(SELECT a.mbid FROM mb.item a WHERE a.id=d.{column})"),
        ),
        (
            name,
            format!(
                "coalesce(d.{column}_name,(SELECT a.title FROM mb.item a WHERE a.id=d.{column}))"
            ),
        ),
    ]
}

/// The table of a kind and the fields it gives.
fn detail(kind: &str) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    let d = |column: &str| format!("d.{column}");
    let span = [
        ("begin", d("begin_date")),
        ("end", d("end_date")),
        ("ended", d("ended")),
    ];
    Some(match kind {
        "artist" => {
            let mut fields = span.to_vec();
            fields.extend(area("area", "area_name", "area"));
            fields.extend(area("begin_area", "begin_area_name", "begin_area"));
            fields.extend(area("end_area", "end_area_name", "end_area"));
            fields.extend([
                ("gender", term("d.gender", "name")),
                ("gender_id", term("d.gender", "mbid")),
                ("ipis", d("ipis")),
                ("isnis", d("isnis")),
            ]);
            ("artist", fields)
        }
        "label" => {
            let mut fields = span.to_vec();
            fields.extend(area("area", "area_name", "area"));
            fields.extend([
                ("label_code", d("label_code")),
                ("ipis", d("ipis")),
                ("isnis", d("isnis")),
            ]);
            ("label", fields)
        }
        "area" => {
            let mut fields = span.to_vec();
            fields.extend([
                ("iso1", d("iso1")),
                ("iso2", d("iso2")),
                ("iso3", d("iso3")),
            ]);
            ("area", fields)
        }
        "place" => {
            let mut fields = span.to_vec();
            fields.extend(area("area", "area_name", "area"));
            fields.extend([
                ("address", d("address")),
                ("latitude", d("latitude")),
                ("longitude", d("longitude")),
            ]);
            ("place", fields)
        }
        "event" => {
            let mut fields = span.to_vec();
            fields.extend([
                ("time", d("start_time")),
                ("setlist", d("setlist")),
                ("cancelled", d("cancelled")),
            ]);
            ("event", fields)
        }
        "instrument" => ("instrument", vec![("about", d("description"))]),
        "work" => {
            let languages = list(
                "t.name",
                "unnest(d.languages) WITH ORDINALITY l(id,n) JOIN mb.term t ON t.id=l.id",
                "l.n",
            );
            (
                "work",
                vec![
                    ("language", term("d.language", "name")),
                    ("languages", languages),
                    ("iswcs", d("iswcs")),
                ],
            )
        }
        "recording" => (
            "recording",
            vec![
                ("length", d("length")),
                ("video", d("video")),
                ("date", d("date")),
                ("isrcs", d("isrcs")),
            ],
        ),
        "release-group" => {
            let secondary =
                "unnest(d.secondary_types) WITH ORDINALITY s(id,n) JOIN mb.term t ON t.id=s.id";
            (
                "release_group",
                vec![
                    ("date", d("date")),
                    ("primary_type", term("d.primary_type", "name")),
                    ("primary_type_id", term("d.primary_type", "mbid")),
                    ("secondary_types", list("t.name", secondary, "s.n")),
                    (
                        "secondary_type_ids",
                        list(
                            "t.mbid",
                            &format!("{secondary} WHERE t.mbid IS NOT NULL"),
                            "s.n",
                        ),
                    ),
                ],
            )
        }
        "release" => ("release", release_fields()),
        _ => return None,
    })
}

fn release_fields() -> Vec<(&'static str, String)> {
    let d = |column: &str| format!("d.{column}");
    let mut fields = vec![
        (
            "album_group",
            "(SELECT g.mbid FROM mb.item g WHERE g.id=d.album_group)".into(),
        ),
        ("status", term("d.status", "name")),
        ("status_id", term("d.status", "mbid")),
        ("packaging", term("d.packaging", "name")),
        ("packaging_id", term("d.packaging", "mbid")),
        ("quality", term("d.quality", "name")),
        ("language", term("d.language", "name")),
        ("script", term("d.script", "name")),
        ("cover_count", d("cover_count")),
        ("cover_artwork", d("cover_artwork")),
        ("cover_front", d("cover_front")),
        ("cover_back", d("cover_back")),
        ("cover_darkened", d("cover_darkened")),
        ("date", d("date")),
        ("barcode", d("barcode")),
        ("asin", d("asin")),
    ];
    let events = "mb.release_event e LEFT JOIN mb.item a ON a.id=e.area WHERE e.release=i.id";
    let labels = "mb.release_label e LEFT JOIN mb.item a ON a.id=e.label WHERE e.release=i.id";
    let media = "mb.medium m LEFT JOIN mb.term t ON t.id=m.format WHERE m.release=i.id";
    let discs = "mb.disc c WHERE c.release=i.id";
    for (name, value, from, order) in [
        (
            "event_dates",
            "coalesce(e.date,'')".to_owned(),
            events,
            "e.ord",
        ),
        (
            "event_areas",
            format!("coalesce(a.mbid,{NIL})"),
            events,
            "e.ord",
        ),
        (
            "event_area_names",
            "coalesce(e.area_name,a.title,'')".into(),
            events,
            "e.ord",
        ),
        (
            "label_ids",
            format!("coalesce(a.mbid,{NIL})"),
            labels,
            "e.ord",
        ),
        (
            "label_names",
            "coalesce(e.label_name,a.title,'')".into(),
            labels,
            "e.ord",
        ),
        (
            "catalog_numbers",
            "e.catalog_number".into(),
            labels,
            "e.ord",
        ),
        (
            "medium_ids",
            format!("coalesce(m.mbid,{NIL})"),
            media,
            "m.ord",
        ),
        ("medium_positions", "m.position".into(), media, "m.ord"),
        (
            "medium_titles",
            "coalesce(m.title,'')".into(),
            media,
            "m.ord",
        ),
        (
            "medium_formats",
            "coalesce(t.name,'')".into(),
            media,
            "m.ord",
        ),
        (
            "medium_format_ids",
            "coalesce(t.mbid::text,'')".into(),
            media,
            "m.ord",
        ),
        ("medium_counts", "m.track_count".into(), media, "m.ord"),
        ("medium_offsets", "m.track_offset".into(), media, "m.ord"),
        ("disc_media", "c.medium_position".into(), discs, "c.ord"),
        ("disc_ids", "c.disc_id".into(), discs, "c.ord"),
        ("disc_sectors", "c.sectors".into(), discs, "c.ord"),
        (
            "disc_offsets",
            "coalesce(to_jsonb(c.offsets),'[]')".into(),
            discs,
            "c.ord",
        ),
    ] {
        fields.push((name, list(&value, from, order)));
    }
    fields
}

/// Whole rows of one kind, those that meet `condition`. With `links`, the
/// relationships of each come along.
fn item_query(kind: &str, condition: &str, links: bool) -> Result<String> {
    let number = kind_id(kind)?;
    let links = if links {
        links_column("")
    } else {
        "NULL::text".into()
    };
    let d = |column: &str| format!("i.{column}");
    let mut fields = vec![
        ("mbid", d("mbid")),
        ("sequence", d("sequence")),
        ("raw_bytes", d("raw_bytes")),
        ("title", d("title")),
        ("sort_name", d("sort_name")),
        ("disambiguation", d("disambiguation")),
        (
            "annotation",
            "(SELECT n.text FROM mb.note n WHERE n.item=i.id)".into(),
        ),
        ("type", term("i.type", "name")),
        ("type_id", term("i.type", "mbid")),
        ("country", term("i.country", "name")),
        ("rating", d("rating")),
        ("votes", d("votes")),
    ];
    fields.extend(credit_lists("i.credit"));
    let aliases =
        "mb.alias a LEFT JOIN mb.term l ON l.id=a.locale LEFT JOIN mb.term t ON t.id=a.type
                   WHERE a.item=i.id";
    for (name, value) in [
        ("alias_names", "a.name"),
        ("alias_sorts", "coalesce(a.sort_name,a.name)"),
        ("alias_locales", "coalesce(l.name,'')"),
        ("alias_types", "coalesce(t.name,'')"),
        ("alias_type_ids", "coalesce(t.mbid::text,'')"),
        (
            "alias_primary",
            "CASE a.is_primary WHEN true THEN 1 WHEN false THEN 0 ELSE -1 END",
        ),
        ("alias_begins", "coalesce(a.begin_date,'')"),
        ("alias_ends", "coalesce(a.end_date,'')"),
        ("alias_ended", "a.ended"),
    ] {
        fields.push((name, list(value, aliases, "a.ord")));
    }
    for (name, value, tag) in [
        ("genre_names", "g.name", false),
        ("genre_ids", "coalesce(g.mbid::text,'')", false),
        ("genre_counts", "x.votes", false),
        ("genre_notes", "coalesce(g.note,'')", false),
        ("tag_names", "g.name", true),
        ("tag_counts", "x.votes", true),
    ] {
        let from = format!(
            "mb.item_genre x JOIN mb.genre g ON g.id=x.genre WHERE x.item=i.id AND x.is_tag={tag}"
        );
        fields.push((name, list(value, &from, "x.ord")));
    }
    let mut row = pairs(&fields);
    if let Some((table, fields)) = detail(kind) {
        row = format!(
            "{row}||coalesce((SELECT {} FROM mb.{table} d WHERE d.id=i.id),'{{}}')",
            pairs(&fields)
        );
    }
    let attributes = if kind == "work" {
        let from = "mb.work_attribute w LEFT JOIN mb.term t ON t.id=w.type WHERE w.work=i.id";
        let fields: Vec<_> = [
            ("attribute_types", "coalesce(t.name,'')"),
            ("attribute_type_ids", "coalesce(t.mbid::text,'')"),
            ("attribute_values", "coalesce(w.value,'')"),
            ("attribute_value_ids", "coalesce(w.value_id::text,'')"),
        ]
        .into_iter()
        .map(|(name, value)| (name, list(value, from, "w.ord")))
        .collect();
        format!("||{}", pairs(&fields))
    } else {
        String::new()
    };
    Ok(format!(
        "SELECT i.mbid,({row}{attributes})::text,{links} FROM mb.item i
         WHERE {condition} AND i.kind={number} AND i.sequence IS NOT NULL"
    ))
}

/// The relationships that the document of record `i` lists, from either
/// side, as one JSON list. `only` narrows them by the kind of the other end.
fn links_column(only: &str) -> String {
    let attributes = |column: &str, value: &str| {
        format!(
            "CASE WHEN {column} IS NULL THEN '[]'::json ELSE
             coalesce((SELECT json_agg({value} ORDER BY n.n) FROM unnest({column})
             WITH ORDINALITY n(id,n) JOIN mb.term t ON t.id=n.id),'[]') END"
        )
    };
    let side = |own: &str, other: &str, direction: &str, kind: &str, mine: &str, theirs: &str| {
        let only = only.replace("other_kind", &format!("y.{kind}"));
        format!(
            "SELECT l.ord_{own} AS ord, json_build_object(
                'source',i.mbid,'type',y.name,'type_id',coalesce(y.mbid::text,''),
                'direction','{direction}','target_kind',k.name,
                'target',coalesce(o.mbid,u.mbid),
                'target_name',coalesce(d.name_{other},o.title,u.address,''),
                'begin',coalesce(d.begin_date,''),'end',coalesce(d.end_date,''),
                'ended',coalesce(d.ended,false),
                'attributes',{}, 'attribute_ids',{},
                'value_names',{}, 'value_texts',coalesce(to_json(d.value_texts),'[]'),
                'credit_attributes',{}, 'credit_texts',coalesce(to_json(d.credit_texts),'[]'),
                'ordering_key',d.ordering_key,
                'source_credit',coalesce(d.{mine},''),'target_credit',coalesce(d.{theirs},'')
             ) AS link
             FROM mb.link l
             JOIN mb.link_type y ON y.id=l.type
             JOIN mb.kind k ON k.id=y.{kind}
             LEFT JOIN mb.link_detail d ON d.link=l.id
             LEFT JOIN mb.item o ON o.id=l.{other}
             LEFT JOIN mb.url u ON u.id=l.{other}
             WHERE l.{own}=i.id AND l.ord_{own} IS NOT NULL {only}",
            attributes("d.attributes", "t.name"),
            attributes("d.attributes", "coalesce(t.mbid::text,'')"),
            attributes("d.value_names", "t.name"),
            attributes("d.credit_names", "t.name"),
        )
    };
    format!(
        "(SELECT json_agg(x.link ORDER BY x.ord)::text FROM ({} UNION ALL {}) x)",
        side("a", "b", "forward", "kind1", "credit_a", "credit_b"),
        side("b", "a", "backward", "kind0", "credit_b", "credit_a"),
    )
}

fn parse_links(text: Option<String>) -> Result<Vec<Link>> {
    Ok(match text {
        Some(text) => serde_json::from_str(&text)?,
        None => Vec::new(),
    })
}

fn track_query() -> String {
    let lists = credit_lists("coalesce(t.credit,s.credit)");
    let fields: Vec<(&str, String)> = [
        ("release", "r.mbid"),
        ("medium", "t.medium"),
        (
            "part",
            "CASE t.part WHEN 0 THEN 'pregap' WHEN 2 THEN 'data' ELSE 'track' END",
        ),
        ("position", "t.position"),
        ("id", "t.mbid"),
        ("number", "coalesce(t.number,t.position::text)"),
        ("title", "coalesce(t.title,s.title)"),
        ("length", "nullif(coalesce(t.length,c.length),-1)"),
        ("recording", "s.mbid"),
    ]
    .into_iter()
    .map(|(k, v)| (k, v.to_owned()))
    .chain(lists.map(|(k, v)| (k, format!("coalesce({v},'[]')"))))
    .collect();
    format!(
        "SELECT ({})::text FROM mb.item r JOIN mb.track t ON t.release=r.id
         JOIN mb.item s ON s.id=t.recording LEFT JOIN mb.recording c ON c.id=s.id
         WHERE r.mbid=ANY($1) AND r.kind=8 ORDER BY r.mbid,t.ord",
        pairs(&fields)
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Relation {
    Groups,
    Releases,
}

impl Relation {
    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::Groups => "release-group",
            Self::Releases => "release",
        }
    }
}

/// What the last update said: when it came, and which kinds we hold.
type Published = (i64, Vec<String>);

#[derive(Clone)]
pub(crate) struct Mirror {
    pub(super) pool: PgPool,
    /// Changes with every update.
    pub(crate) version: u64,
    kinds: Vec<String>,
}

fn item_row(text: &str) -> Result<Value> {
    let mut row = blank_row();
    let held: Map<String, Value> = serde_json::from_str(text)?;
    row.extend(held.into_iter().filter(|(_, v)| !v.is_null()));
    Ok(Value::Object(row))
}

impl Mirror {
    /// The mirror, when this server is set to read it and it is loaded.
    pub(crate) async fn published(pool: &PgPool) -> Result<Option<Self>> {
        if !super::read_enabled() {
            return Ok(None);
        }
        Self::open(pool).await
    }

    /// The mirror, when it is loaded. Looked up at most every two seconds.
    pub(super) async fn open(pool: &PgPool) -> Result<Option<Self>> {
        static RECENT: tokio::sync::Mutex<Option<(Instant, Option<Published>)>> =
            tokio::sync::Mutex::const_new(None);
        let mut recent = RECENT.lock().await;
        let held = match recent.as_ref() {
            Some((read, held)) if read.elapsed() < Duration::from_secs(2) => held.clone(),
            _ => {
                // The last index that the load builds marks it as usable.
                let held: Option<Published> = sqlx::query_as(
                    "SELECT (extract(epoch FROM (SELECT max(applied_at) FROM mb.update))*1000)::int8,
                        kinds FROM mb.update
                     WHERE kinds IS NOT NULL AND to_regclass('mb.link_b') IS NOT NULL
                     ORDER BY sequence DESC LIMIT 1",
                )
                .fetch_optional(pool)
                .await?;
                *recent = Some((Instant::now(), held.clone()));
                held
            }
        };
        Ok(held.map(|(version, kinds)| Self {
            pool: pool.clone(),
            version: version.try_into().unwrap_or_default(),
            kinds,
        }))
    }

    /// Whatever is in the tables, for the comparison with ClickHouse.
    pub(super) fn unchecked(pool: PgPool) -> Self {
        Self {
            pool,
            version: 0,
            kinds: super::TYPES.iter().map(|k| k.to_string()).collect(),
        }
    }

    pub(crate) fn has(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| k == kind)
    }

    /// The one kind of record that has this ID.
    pub(crate) async fn kind(&self, id: Uuid) -> Result<Option<String>> {
        let found: Vec<i16> = sqlx::query_scalar(
            "SELECT kind FROM mb.item WHERE mbid=$1 AND sequence IS NOT NULL LIMIT 2",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(match found[..] {
            [kind] => usize::try_from(kind)
                .ok()
                .and_then(|k| KINDS.get(k))
                .filter(|name| self.has(name))
                .map(|name| name.to_string()),
            _ => None,
        })
    }

    async fn fetch(
        &self,
        kind: &str,
        wanted: &[Uuid],
        links: bool,
    ) -> Result<Vec<(Uuid, String, Option<String>)>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let sql = item_query(kind, "i.mbid=ANY($1)", links)?;
        Ok(sqlx::query_as(AssertSqlSafe(sql))
            .bind(wanted)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The rows of records that we hold, by ID.
    pub(super) async fn items(&self, kind: &str, wanted: &[Uuid]) -> Result<HashMap<Uuid, Value>> {
        self.fetch(kind, wanted, false)
            .await?
            .into_iter()
            .map(|(id, text, _)| Ok((id, item_row(&text)?)))
            .collect()
    }

    /// Complete records with their links, without the tracks of a release.
    pub(super) async fn records(
        &self,
        kind: &str,
        wanted: &[Uuid],
    ) -> Result<HashMap<Uuid, Value>> {
        self.fetch(kind, wanted, true)
            .await?
            .into_iter()
            .map(|(id, text, links)| {
                let links = parse_links(links)?
                    .into_iter()
                    .map(record::relation)
                    .collect();
                Ok((id, record::assemble(kind, &item_row(&text)?, links)))
            })
            .collect()
    }

    /// The groups of releases, asked for by the releases.
    async fn groups_of(&self, releases: &[Uuid]) -> Result<HashMap<Uuid, Value>> {
        let sql = item_query(
            "release-group",
            "i.id IN (SELECT d.album_group FROM mb.item r JOIN mb.release d ON d.id=r.id
                      WHERE r.mbid=ANY($1) AND r.kind=8)",
            false,
        )?;
        let rows: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(releases)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(id, text, _)| Ok((id, record::document("release-group", &item_row(&text)?))))
            .collect()
    }

    pub(crate) async fn get(&self, kind: &str, id: Uuid) -> Result<Option<Value>> {
        Ok(self.documents(kind, &[id]).await?.remove(&id))
    }

    /// Whole documents of records of one kind, by ID, in the shape of the
    /// MusicBrainz API. Meant for up to a few hundred: releases take five
    /// statements in three round trips, the other kinds fewer.
    pub(crate) async fn documents(&self, kind: &str, ids: &[Uuid]) -> Result<HashMap<Uuid, Value>> {
        let mut docs = match kind {
            "release" => {
                let (mut docs, tracks, groups) = tokio::try_join!(
                    self.records(kind, ids),
                    self.tracks(ids),
                    self.groups_of(ids)
                )?;
                let songs: BTreeSet<Uuid> = tracks.iter().map(|t| t.recording).collect();
                let songs = self
                    .records("recording", &songs.into_iter().collect::<Vec<_>>())
                    .await?;
                let mut placed: HashMap<Uuid, Vec<_>> = HashMap::new();
                for t in tracks {
                    placed
                        .entry(t.release)
                        .or_default()
                        .push(record::track(t, &songs));
                }
                for (id, doc) in &mut docs {
                    let group = doc["release-group"]["id"]
                        .as_str()
                        .and_then(|g| g.parse::<Uuid>().ok())
                        .and_then(|g| groups.get(&g));
                    if let Some(group) = group {
                        doc["release-group"] = group.clone();
                    }
                    if let Some(tracks) = placed.get(id) {
                        record::place_tracks(doc, tracks);
                    }
                }
                docs
            }
            "recording" => {
                let (mut docs, mut releases) =
                    tokio::try_join!(self.records(kind, ids), self.song_releases(ids, 25))?;
                for (id, doc) in &mut docs {
                    doc["releases"] = releases.remove(id).unwrap_or_default().into();
                }
                docs
            }
            _ => self.records(kind, ids).await?,
        };
        self.real_names(&mut docs).await?;
        Ok(docs)
    }

    /// Documents without relationships, tracks and release lists, with one
    /// statement: title, credit as printed, date and genres.
    #[allow(dead_code)] // For the catalogue.
    pub(crate) async fn outlines(&self, kind: &str, ids: &[Uuid]) -> Result<HashMap<Uuid, Value>> {
        Ok(self
            .items(kind, ids)
            .await?
            .into_iter()
            .map(|(id, row)| (id, record::document(kind, &row)))
            .collect())
    }

    /// Artist records, for joining their provider IDs.
    pub(super) async fn artists(&self, ids: &[Uuid]) -> Result<Vec<Value>> {
        // Only addresses join artists. A popular one has thousands of others.
        let sql = format!(
            "SELECT i.mbid,{} FROM mb.item i
             WHERE i.mbid=ANY($1) AND i.kind={} AND i.sequence IS NOT NULL",
            links_column("AND other_kind=12"),
            kind_id("artist")?
        );
        let (rows, links) = tokio::try_join!(self.items("artist", ids), async {
            Ok(
                sqlx::query_as::<_, (Uuid, Option<String>)>(AssertSqlSafe(sql))
                    .bind(ids)
                    .fetch_all(&self.pool)
                    .await?,
            )
        })?;
        let mut links: HashMap<Uuid, Option<String>> = links.into_iter().collect();
        rows.into_iter()
            .map(|(id, row)| {
                let links = parse_links(links.remove(&id).flatten())?
                    .into_iter()
                    .map(record::relation)
                    .collect();
                Ok(record::assemble("artist", &row, links))
            })
            .collect()
    }

    /// The release groups of an artist, or the releases of a group, newest
    /// first, with how many there are. No limit means all.
    pub(crate) async fn list(
        &self,
        id: Uuid,
        relation: Relation,
        limit: Option<i64>,
        offset: i64,
    ) -> Result<Vec<(i64, Value)>> {
        let kind = relation.kind();
        let from = match relation {
            Relation::Groups => {
                "SELECT x.id,x.mbid,d.date FROM mb.item a
                 JOIN mb.credit_artist c ON c.artist=a.id
                 JOIN mb.item x ON x.credit=c.credit AND x.kind=9 AND x.sequence IS NOT NULL
                 LEFT JOIN mb.release_group d ON d.id=x.id
                 WHERE a.mbid=$1 AND a.kind=2 GROUP BY x.id,x.mbid,d.date"
            }
            Relation::Releases => {
                "SELECT x.id,x.mbid,d.date FROM mb.item g
                 JOIN mb.release d ON d.album_group=g.id
                 JOIN mb.item x ON x.id=d.id AND x.sequence IS NOT NULL
                 WHERE g.mbid=$1 AND g.kind=9"
            }
        };
        let rows = item_query(kind, "i.id=ANY(ARRAY(SELECT id FROM page))", false)?;
        let sql = format!(
            "WITH page AS MATERIALIZED (
                 SELECT id,mbid,count(*) OVER () AS total,
                     row_number() OVER (ORDER BY date DESC NULLS LAST,mbid) AS place
                 FROM ({from}) found ORDER BY place LIMIT $2 OFFSET $3)
             SELECT page.total,w.doc FROM page
             JOIN ({rows}) w(mbid,doc,links) ON w.mbid=page.mbid ORDER BY page.place"
        );
        let rows: Vec<(i64, String)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(total, text)| Ok((total, record::summary(kind, &item_row(&text)?))))
            .collect()
    }

    /// As `list` for many records at once, in one statement: at most `limit`
    /// for each, newest first, with how many that record has.
    pub(crate) async fn lists(
        &self,
        ids: &[Uuid],
        relation: Relation,
        limit: i64,
    ) -> Result<HashMap<Uuid, Vec<(i64, Value)>>> {
        let kind = relation.kind();
        let from = match relation {
            Relation::Groups => {
                "SELECT a.mbid AS owner,x.id,x.mbid,d.date FROM mb.item a
                 JOIN mb.credit_artist c ON c.artist=a.id
                 JOIN mb.item x ON x.credit=c.credit AND x.kind=9 AND x.sequence IS NOT NULL
                 LEFT JOIN mb.release_group d ON d.id=x.id
                 WHERE a.mbid=ANY($1) AND a.kind=2 GROUP BY a.mbid,x.id,x.mbid,d.date"
            }
            Relation::Releases => {
                "SELECT g.mbid AS owner,x.id,x.mbid,d.date FROM mb.item g
                 JOIN mb.release d ON d.album_group=g.id
                 JOIN mb.item x ON x.id=d.id AND x.sequence IS NOT NULL
                 WHERE g.mbid=ANY($1) AND g.kind=9"
            }
        };
        let rows = item_query(kind, "i.id=ANY(ARRAY(SELECT id FROM page))", false)?;
        let sql = format!(
            "WITH page AS MATERIALIZED (
                 SELECT owner,id,mbid,total,place FROM (
                     SELECT owner,id,mbid,count(*) OVER (PARTITION BY owner) AS total,
                         row_number() OVER (PARTITION BY owner ORDER BY date DESC NULLS LAST,mbid)
                             AS place
                     FROM ({from}) found) ranked
                 WHERE place<=$2)
             SELECT page.owner,page.total,w.doc FROM page
             JOIN ({rows}) w(mbid,doc,links) ON w.mbid=page.mbid ORDER BY page.owner,page.place"
        );
        let rows: Vec<(Uuid, i64, String)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(ids)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        let mut lists: HashMap<Uuid, Vec<(i64, Value)>> = HashMap::new();
        for (owner, total, text) in rows {
            lists
                .entry(owner)
                .or_default()
                .push((total, record::summary(kind, &item_row(&text)?)));
        }
        Ok(lists)
    }

    async fn real_names(&self, docs: &mut HashMap<Uuid, Value>) -> Result<()> {
        let mut wanted = BTreeSet::new();
        for doc in docs.values_mut() {
            record::credited(doc, &mut |artist| {
                wanted.extend(artist["id"].as_str().and_then(|id| id.parse::<Uuid>().ok()));
            });
        }
        let artists = self
            .items("artist", &wanted.into_iter().collect::<Vec<_>>())
            .await?;
        for doc in docs.values_mut() {
            record::name_artists(doc, &artists);
        }
        Ok(())
    }

    async fn tracks(&self, releases: &[Uuid]) -> Result<Vec<Track>> {
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(track_query()))
            .bind(releases)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| Ok(serde_json::from_str(row)?))
            .collect()
    }

    /// The releases each recording is on.
    pub(super) async fn song_releases(
        &self,
        songs: &[Uuid],
        each: usize,
    ) -> Result<HashMap<Uuid, Vec<Value>>> {
        type On = (
            Uuid,
            Uuid,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<On> = sqlx::query_as(
            "SELECT w.mbid,o.mbid,o.title,d.date,c.name,t.name
             FROM unnest($1::uuid[]) q(mbid)
             JOIN mb.item w ON w.mbid=q.mbid AND w.kind=7
             CROSS JOIN LATERAL (
                 SELECT r.id,r.mbid,r.title,r.country FROM mb.item r
                 WHERE r.id IN (SELECT release FROM mb.track WHERE recording=w.id)
                   AND r.sequence IS NOT NULL
                 ORDER BY r.mbid LIMIT $2) o
             JOIN mb.release d ON d.id=o.id
             LEFT JOIN mb.term c ON c.id=o.country
             LEFT JOIN mb.term t ON t.id=d.status
             ORDER BY w.mbid,o.mbid",
        )
        .bind(songs)
        .bind(i64::try_from(each)?)
        .fetch_all(&self.pool)
        .await?;
        let mut found: HashMap<Uuid, Vec<Value>> = HashMap::new();
        for (song, release, title, date, country, status) in rows {
            let row = json!({"title": title, "date": date.unwrap_or_default(),
                "country": country.unwrap_or_default(), "status": status.unwrap_or_default()});
            found
                .entry(song)
                .or_default()
                .push(record::on_release(release, &row));
        }
        Ok(found)
    }

    /// The artist and work links of records.
    async fn credit_links(&self, kind: &str, wanted: &[Uuid]) -> Result<Vec<Link>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {} FROM mb.item i
             WHERE i.mbid=ANY($1) AND i.kind={} AND i.sequence IS NOT NULL",
            links_column("AND other_kind IN (2,11)"),
            kind_id(kind)?
        );
        let rows: Vec<Option<String>> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(wanted)
            .fetch_all(&self.pool)
            .await?;
        let mut found = Vec::new();
        for row in rows {
            found.extend(parse_links(row)?);
        }
        Ok(found)
    }

    /// Credits of many recordings and releases with a fixed number of reads.
    pub(crate) async fn credits(
        &self,
        recordings: &[Uuid],
        releases: &[Uuid],
    ) -> Result<CreditPage> {
        let mut page = CreditPage::default();
        let (release_links, recording_links) = tokio::try_join!(
            self.credit_links("release", releases),
            self.credit_links("recording", recordings)
        )?;
        for link in release_links {
            if link.target_kind == "artist" {
                let source = link.source;
                page.releases
                    .entry(source)
                    .or_default()
                    .push(record::role(link));
            }
        }
        let mut performed: Vec<(Uuid, Uuid, String)> = Vec::new();
        for link in recording_links {
            let source = link.source;
            if link.target_kind == "artist" {
                let entry: &mut RecordingCredits = page.recordings.entry(source).or_default();
                entry.credits.push(record::role(link));
            } else if link.r#type == "performance" {
                performed.push((source, link.target, link.target_name));
            }
        }
        let works: BTreeSet<Uuid> = performed.iter().map(|(_, work, _)| *work).collect();
        let works: Vec<Uuid> = works.into_iter().collect();
        let mut writers: HashMap<Uuid, Vec<ArtistRole>> = HashMap::new();
        for link in self.credit_links("work", &works).await? {
            if link.target_kind == "artist" {
                writers
                    .entry(link.source)
                    .or_default()
                    .push(record::role(link));
            }
        }
        for (recording, id, title) in performed {
            let entry = page.recordings.entry(recording).or_default();
            if !entry.works.iter().any(|work| work.id == id) {
                entry.works.push(PerformedWork {
                    id,
                    title,
                    credits: writers.get(&id).cloned().unwrap_or_default(),
                });
            }
        }
        Ok(page)
    }

    /// Records and their size by kind.
    pub(super) async fn stats(&self) -> Result<Value> {
        let types: Vec<(i16, i64, i64)> = sqlx::query_as(
            "SELECT kind,count(*),coalesce(sum(raw_bytes),0)::int8 FROM mb.item
             WHERE sequence IS NOT NULL GROUP BY kind ORDER BY kind",
        )
        .fetch_all(&self.pool)
        .await?;
        let bytes: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(pg_total_relation_size(c.oid)),0)::int8 FROM pg_class c
             JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='mb' AND c.relkind IN ('r','S')",
        )
        .fetch_one(&self.pool)
        .await?;
        let types: Vec<Value> = types
            .into_iter()
            .map(|(kind, records, raw_bytes)| {
                let kind = usize::try_from(kind).ok().and_then(|k| KINDS.get(k));
                json!({"kind": kind, "records": records, "raw_bytes": raw_bytes})
            })
            .collect();
        Ok(json!({"storage": "postgres", "storage_bytes": bytes, "types": types}))
    }
}
