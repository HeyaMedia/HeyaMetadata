//! Read MusicBrainz records from the music tables. Rows are fetched in the
//! shape that `record` turns into documents of the MusicBrainz JSON API.
//! A round trip costs more than the query, so one statement brings a whole
//! set of records, and reads that need nothing of each other run together.
use super::{
    kinds,
    record::{self, Link, Track},
};
use anyhow::Result;
use heya_metadata_api::{ArtistRole, CreditPage, PerformedWork, RecordingCredits};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// What a row holds where a value is absent.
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

/// Only items with a record are MusicBrainz documents. The others are names.
const RECORD: &str = "EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)";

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
    format!("(SELECT t.{field} FROM terms t WHERE t.id={column})")
}

/// The names of a list of terms, in its order.
fn terms(column: &str, value: &str, only: &str) -> String {
    format!(
        "CASE WHEN {column} IS NULL THEN '[]'::jsonb ELSE
         (SELECT jsonb_agg({value} ORDER BY n.n) FROM unnest({column})
          WITH ORDINALITY n(id,n) JOIN terms t ON t.id=n.id {only}) END"
    )
}

fn credit_lists(credit: &str) -> [(&'static str, String); 3] {
    let from = format!(
        "artist_credit_names c JOIN items a ON a.id=c.artist_id WHERE c.artist_credit_id={credit}"
    );
    [
        ("credits", list("a.uuid", &from, "c.position")),
        ("credit_names", list("c.name", &from, "c.position")),
        (
            "credit_joins",
            list("coalesce(c.join_phrase,'')", &from, "c.position"),
        ),
    ]
}

/// An area and its name.
fn area(field: &'static str, name: &'static str, column: &str) -> [(&'static str, String); 2] {
    let of = |value: &str| format!("(SELECT a.{value} FROM items a WHERE a.id=d.{column})");
    [(field, of("uuid")), (name, of("title"))]
}

/// The table of a kind and the fields it gives.
fn detail(kind: &str) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    let (table, _) = kinds::table(kind)?;
    let d = |column: &str| format!("d.{column}");
    let category = [
        ("type", term("d.type_id", "name")),
        ("type_id", term("d.type_id", "musicbrainz_id")),
    ];
    let span = [
        ("begin", "i.date".to_owned()),
        ("end", d("end_date")),
        ("ended", d("ended")),
    ];
    let mut fields = Vec::new();
    match kind {
        "artist" => {
            fields.extend(category);
            fields.extend(span);
            fields.extend(area("area", "area_name", "area_id"));
            fields.extend(area("begin_area", "begin_area_name", "begin_area_id"));
            fields.extend(area("end_area", "end_area_name", "end_area_id"));
            fields.extend([
                ("country", term("d.country_id", "name")),
                ("gender", term("d.gender_id", "name")),
                ("gender_id", term("d.gender_id", "musicbrainz_id")),
                ("ipis", d("ipis")),
                ("isnis", d("isnis")),
            ]);
        }
        "label" => {
            fields.extend(category);
            fields.extend(span);
            fields.extend(area("area", "area_name", "area_id"));
            fields.extend([
                ("country", term("d.country_id", "name")),
                ("label_code", d("label_code")),
                ("ipis", d("ipis")),
                ("isnis", d("isnis")),
            ]);
        }
        "area" => {
            fields.extend(category);
            fields.extend(span);
            // The three standards differ in the shape of their codes.
            for (name, shape) in [
                ("iso1", "length(c)=2"),
                ("iso2", "c LIKE '%-%'"),
                ("iso3", "length(c)=4 AND c NOT LIKE '%-%'"),
            ] {
                fields.push((
                    name,
                    list("c", &format!("unnest(d.iso_codes) c WHERE {shape}"), "c"),
                ));
            }
        }
        "place" => {
            fields.extend(category);
            fields.extend(span);
            fields.extend(area("area", "area_name", "area_id"));
            fields.extend([
                ("address", d("address")),
                ("latitude", d("latitude")),
                ("longitude", d("longitude")),
            ]);
        }
        "event" => {
            fields.extend(category);
            fields.extend(span);
            fields.extend([
                ("time", d("start_time")),
                ("setlist", d("setlist")),
                ("cancelled", d("cancelled")),
            ]);
        }
        "instrument" => {
            fields.extend(category);
            fields.push((
                "about",
                "(SELECT x.text FROM descriptions x WHERE x.item_id=i.id
                  AND x.provider='musicbrainz' AND x.type='overview' LIMIT 1)"
                    .into(),
            ));
        }
        "work" => {
            fields.extend(category);
            fields.extend([
                (
                    "language",
                    "CASE cardinality(d.language_ids) WHEN 1 THEN
                     (SELECT t.name FROM terms t WHERE t.id=d.language_ids[1])
                     ELSE CASE WHEN d.language_ids IS NOT NULL THEN 'mul' END END"
                        .into(),
                ),
                ("languages", terms("d.language_ids", "t.name", "")),
                ("iswcs", d("iswcs")),
            ]);
        }
        "recording" => {
            fields.extend(credit_lists("d.artist_credit_id"));
            fields.extend([
                ("length", d("length_ms")),
                ("video", d("is_video")),
                ("date", "i.date".into()),
                ("isrcs", d("isrcs")),
            ]);
        }
        "release-group" => {
            fields.extend(credit_lists("d.artist_credit_id"));
            fields.extend([
                ("date", "i.date".into()),
                ("primary_type", term("d.type_id", "name")),
                ("primary_type_id", term("d.type_id", "musicbrainz_id")),
                ("secondary_types", terms("d.other_type_ids", "t.name", "")),
                (
                    "secondary_type_ids",
                    terms(
                        "d.other_type_ids",
                        "t.musicbrainz_id",
                        "WHERE t.musicbrainz_id IS NOT NULL",
                    ),
                ),
            ]);
        }
        "release" => {
            fields.extend(credit_lists("d.artist_credit_id"));
            fields.extend(release_fields());
        }
        _ => return None,
    }
    Some((table, fields))
}

fn release_fields() -> Vec<(&'static str, String)> {
    let d = |column: &str| format!("d.{column}");
    let mut fields = vec![
        (
            "album_group",
            "(SELECT g.uuid FROM items g WHERE g.id=d.album_id)".into(),
        ),
        ("status", term("d.status_id", "name")),
        ("status_id", term("d.status_id", "musicbrainz_id")),
        ("packaging", term("d.packaging_id", "name")),
        ("packaging_id", term("d.packaging_id", "musicbrainz_id")),
        ("quality", term("d.quality_id", "name")),
        ("language", term("d.language_id", "name")),
        ("script", term("d.script_id", "name")),
        ("country", term("d.country_id", "name")),
        ("cover_count", d("cover_count")),
        ("cover_artwork", "d.cover_count>0".into()),
        ("cover_front", d("has_front")),
        ("cover_back", d("has_back")),
        ("date", "i.date".into()),
        ("barcode", d("barcode")),
        ("asin", d("asin")),
    ];
    let events = "release_countries e LEFT JOIN items a ON a.id=e.area_id WHERE e.release_id=i.id";
    let labels = "release_labels e LEFT JOIN items a ON a.id=e.label_id WHERE e.release_id=i.id";
    let media = "discs m LEFT JOIN terms t ON t.id=m.format_id WHERE m.release_id=i.id";
    let discs = "discs m JOIN disc_ids c ON c.disc_id=m.id WHERE m.release_id=i.id";
    for (name, value, from, order) in [
        (
            "event_dates",
            "coalesce(e.date,'')".to_owned(),
            events,
            "e.position",
        ),
        (
            "event_areas",
            format!("coalesce(a.uuid,{NIL})"),
            events,
            "e.position",
        ),
        (
            "event_area_names",
            "coalesce(a.title,'')".into(),
            events,
            "e.position",
        ),
        (
            "label_ids",
            format!("coalesce(a.uuid,{NIL})"),
            labels,
            "e.position",
        ),
        (
            "label_names",
            "coalesce(a.title,'')".into(),
            labels,
            "e.position",
        ),
        (
            "catalog_numbers",
            "e.catalog_number".into(),
            labels,
            "e.position",
        ),
        (
            "medium_ids",
            format!("coalesce(m.uuid,{NIL})"),
            media,
            "m.position",
        ),
        ("medium_positions", "m.position".into(), media, "m.position"),
        (
            "medium_titles",
            "coalesce(m.title,'')".into(),
            media,
            "m.position",
        ),
        (
            "medium_formats",
            "coalesce(t.name,'')".into(),
            media,
            "m.position",
        ),
        (
            "medium_format_ids",
            "coalesce(t.musicbrainz_id::text,'')".into(),
            media,
            "m.position",
        ),
        ("medium_counts", "m.track_count".into(), media, "m.position"),
        (
            "disc_media",
            "m.position".into(),
            discs,
            "m.position,c.code",
        ),
        ("disc_ids", "c.code".into(), discs, "m.position,c.code"),
        (
            "disc_sectors",
            "c.sectors".into(),
            discs,
            "m.position,c.code",
        ),
        (
            "disc_offsets",
            "coalesce(to_jsonb(c.offsets),'[]')".into(),
            discs,
            "m.position,c.code",
        ),
    ] {
        fields.push((name, list(&value, from, order)));
    }
    fields
}

/// Whole rows of one kind, those that meet `condition`. With `links`, the
/// relationships of each come along.
fn item_query(kind: &str, condition: &str, links: bool) -> Result<String> {
    let item = kinds::item_kind(kind);
    anyhow::ensure!(super::TYPES.contains(&kind), "unknown kind {kind}");
    let links = if links {
        links_column(Only::All)
    } else {
        "NULL::text".into()
    };
    let d = |column: &str| format!("i.{column}");
    let rating = |value: &str| {
        format!(
            "(SELECT r.{value} FROM ratings r WHERE r.item_id=i.id
              AND r.provider='musicbrainz' AND r.site='musicbrainz')"
        )
    };
    let mut fields = vec![
        ("mbid", d("uuid")),
        ("title", d("title")),
        ("sort_name", d("sort_title")),
        ("disambiguation", d("disambiguation")),
        (
            "annotation",
            "(SELECT x.text FROM descriptions x WHERE x.item_id=i.id
              AND x.provider='musicbrainz' AND x.type='note' LIMIT 1)"
                .into(),
        ),
        ("rating", rating("value")),
        ("votes", rating("votes")),
    ];
    let aliases = "titles a LEFT JOIN terms l ON l.id=a.language_id
                   WHERE a.item_id=i.id AND a.provider='musicbrainz'";
    for (name, value) in [
        ("alias_names", "a.title"),
        ("alias_sorts", "coalesce(a.sort_title,a.title)"),
        ("alias_locales", "coalesce(l.name,'')"),
        (
            "alias_types",
            "CASE a.type WHEN 'legal name' THEN 'Legal name'
             WHEN 'search hint' THEN 'Search hint' ELSE '' END",
        ),
        ("alias_type_ids", "''::text"),
        ("alias_primary", "CASE WHEN a.is_primary THEN 1 ELSE -1 END"),
        ("alias_begins", "coalesce(a.begin_date,'')"),
        ("alias_ends", "coalesce(a.end_date,'')"),
        ("alias_ended", "a.end_date IS NOT NULL"),
    ] {
        fields.push((name, list(value, aliases, "a.position")));
    }
    for (name, value, tag) in [
        ("genre_names", "g.name", "genre"),
        ("genre_ids", "coalesce(g.musicbrainz_id::text,'')", "genre"),
        ("genre_counts", "x.votes", "genre"),
        ("genre_notes", "coalesce(g.note,'')", "genre"),
        ("tag_names", "g.name", "tag"),
        ("tag_counts", "x.votes", "tag"),
    ] {
        let from = format!(
            "item_genres x JOIN genres g ON g.id=x.genre_id
             WHERE x.item_id=i.id AND x.provider='musicbrainz' AND g.type='{tag}'"
        );
        fields.push((name, list(value, &from, "x.position")));
    }
    let mut row = pairs(&fields);
    if let Some((table, fields)) = detail(kind) {
        row = format!(
            "{row}||coalesce((SELECT {} FROM {table} d WHERE d.item_id=i.id),'{{}}')",
            pairs(&fields)
        );
    }
    let attributes = if kind == "work" {
        let from = "work_attributes w LEFT JOIN terms t ON t.id=w.type_id WHERE w.work_id=i.id";
        let fields: Vec<_> = [
            ("attribute_types", "coalesce(t.name,'')"),
            ("attribute_type_ids", "coalesce(t.musicbrainz_id::text,'')"),
            ("attribute_values", "coalesce(w.value,'')"),
            ("attribute_value_ids", "coalesce(w.value_id::text,'')"),
        ]
        .into_iter()
        .map(|(name, value)| (name, list(value, from, "w.position")))
        .collect();
        format!("||{}", pairs(&fields))
    } else {
        String::new()
    };
    Ok(format!(
        "SELECT i.uuid,({row}{attributes})::text,{links} FROM items i
         WHERE {condition} AND i.kind='{item}' AND {RECORD}"
    ))
}

/// Which relationships of a record to read.
#[derive(Clone, Copy)]
enum Only {
    All,
    /// Those with artists and works.
    Credits,
    /// Those with artists.
    Artists,
}

/// The web addresses of record `i`, as relationships.
const ADDRESSES: &str = "SELECT NULL::int AS ord, json_build_object(
        'source',i.uuid,'type',w.type,'type_id','','direction','forward','target_kind','url',
        'target','00000000-0000-0000-0000-000000000000','target_name',w.url,
        'begin','','end','','ended',w.ended,'attributes','[]'::json,'attribute_ids','[]'::json,
        'value_names','[]'::json,'value_texts','[]'::json,'credit_attributes','[]'::json,
        'credit_texts','[]'::json,'ordering_key',NULL,'source_credit','','target_credit','') AS link
    FROM websites w WHERE w.item_id=i.id AND w.provider='musicbrainz'";

/// The relationships that the document of record `i` lists, from either
/// side, as one JSON list.
fn links_column(only: Only) -> String {
    let attributes = |column: &str, value: &str| {
        format!(
            "CASE WHEN {column} IS NULL THEN '[]'::json ELSE
             coalesce((SELECT json_agg({value} ORDER BY n.n) FROM unnest({column})
             WITH ORDINALITY n(id,n) JOIN terms t ON t.id=n.id),'[]') END"
        )
    };
    let side = |own: &str, other: &str, direction: &str| {
        let kind = format!("y.{other}_kind");
        let filter = match only {
            Only::All => String::new(),
            Only::Credits => format!("AND {kind} IN ('artist','work')"),
            Only::Artists => format!("AND {kind}='artist'"),
        };
        format!(
            "SELECT l.{own}_position AS ord, json_build_object(
                'source',i.uuid,'type',y.name,'type_id',coalesce(y.musicbrainz_id::text,''),
                'direction','{direction}','target_kind',{target},
                'target',o.uuid,'target_name',o.title,
                'begin',coalesce(d.begin_date,''),'end',coalesce(d.end_date,''),
                'ended',coalesce(d.ended,false),
                'attributes',{}, 'attribute_ids',{},
                'value_names',{}, 'value_texts',coalesce(to_json(d.attribute_values),'[]'),
                'credit_attributes',{}, 'credit_texts',coalesce(to_json(d.credited_names),'[]'),
                'ordering_key',d.ordering,
                'source_credit',coalesce(d.{own}_name,''),'target_credit',coalesce(d.{other}_name,'')
             ) AS link
             FROM links l
             JOIN link_types y ON y.id=l.type_id
             JOIN items o ON o.id=l.{other}_id
             LEFT JOIN link_details d ON d.link_id=l.id
             WHERE l.{own}_id=i.id AND l.{own}_position IS NOT NULL {filter}",
            attributes("d.attribute_ids", "t.name"),
            attributes("d.attribute_ids", "coalesce(t.musicbrainz_id::text,'')"),
            attributes("d.value_ids", "t.name"),
            attributes("d.credited_ids", "t.name"),
            target = kinds::sql_name(&kind),
        )
    };
    let addresses = match only {
        Only::All => format!("UNION ALL {ADDRESSES}"),
        Only::Credits | Only::Artists => String::new(),
    };
    format!(
        "(SELECT json_agg(x.link ORDER BY x.ord)::text FROM ({} UNION ALL {} {addresses}) x)",
        side("from", "to", "forward"),
        side("to", "from", "backward"),
    )
}

fn parse_links(text: Option<String>) -> Result<Vec<Link>> {
    Ok(match text {
        Some(text) => serde_json::from_str(&text)?,
        None => Vec::new(),
    })
}

fn track_query() -> String {
    let lists = credit_lists("coalesce(t.artist_credit_id,c.artist_credit_id)");
    let fields: Vec<(&str, String)> = [
        ("release", "r.uuid".to_owned()),
        ("medium", "m.position".into()),
        (
            "part",
            "CASE t.part WHEN 0 THEN 'pregap' WHEN 2 THEN 'data' ELSE 'track' END".into(),
        ),
        ("position", "t.position".into()),
        ("id", format!("coalesce(t.uuid,{NIL})")),
        ("number", "coalesce(t.number,t.position::text)".into()),
        ("title", "coalesce(t.title,s.title)".into()),
        (
            "length",
            "nullif(coalesce(t.length_ms,c.length_ms),-1)".into(),
        ),
        ("recording", "s.uuid".into()),
    ]
    .into_iter()
    .chain(lists.map(|(k, v)| (k, format!("coalesce({v},'[]')"))))
    .collect();
    format!(
        "SELECT ({})::text FROM items r JOIN tracks t ON t.release_id=r.id
         JOIN discs m ON m.id=t.disc_id
         JOIN items s ON s.id=t.song_id LEFT JOIN songs c ON c.item_id=s.id
         WHERE r.uuid=ANY($1) AND r.kind='release'
         ORDER BY r.uuid,m.position,t.part,t.position",
        pairs(&fields)
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Relation {
    Groups,
    Releases,
}

/// From this many release groups on, an artist's page of them is read by date.
const MANY: i64 = 20_000;
/// How far into such a list the walk by date is still the shorter way.
const NEAR: i64 = 2_000;

impl Relation {
    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::Groups => "release-group",
            Self::Releases => "release",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Mirror {
    pub(super) pool: PgPool,
    /// Changes with every update.
    pub(crate) version: u64,
}

fn item_row(text: &str) -> Result<Value> {
    let mut row = blank_row();
    let held: Map<String, Value> = serde_json::from_str(text)?;
    row.extend(held.into_iter().filter(|(_, v)| !v.is_null()));
    Ok(Value::Object(row))
}

impl Mirror {
    /// The mirror, when something is loaded. Looked up at most every two
    /// seconds.
    pub(crate) async fn published(pool: &PgPool) -> Result<Option<Self>> {
        static RECENT: tokio::sync::Mutex<Option<(Instant, Option<i64>)>> =
            tokio::sync::Mutex::const_new(None);
        let mut recent = RECENT.lock().await;
        let held = match recent.as_ref() {
            Some((read, held)) if read.elapsed() < Duration::from_secs(2) => *held,
            _ => {
                let held: Option<i64> = sqlx::query_scalar(
                    "SELECT (extract(epoch FROM max(applied_at))*1000)::int8
                     FROM musicbrainz_updates",
                )
                .fetch_one(pool)
                .await?;
                *recent = Some((Instant::now(), held));
                held
            }
        };
        Ok(held.map(|version| Self {
            pool: pool.clone(),
            version: version.try_into().unwrap_or_default(),
        }))
    }

    pub(crate) fn has(&self, kind: &str) -> bool {
        super::TYPES.contains(&kind)
    }

    /// The kind of the record that has this ID.
    pub(crate) async fn kind(&self, id: Uuid) -> Result<Option<String>> {
        let found: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT i.kind::text FROM items i WHERE i.uuid=$1 AND {RECORD}"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found
            .and_then(|kind| kinds::of_item(&kind))
            .map(str::to_owned))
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
        let sql = item_query(kind, "i.uuid=ANY($1)", links)?;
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
            "i.id IN (SELECT d.album_id FROM items r JOIN releases d ON d.item_id=r.id
                      WHERE r.uuid=ANY($1) AND r.kind='release')",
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
            "SELECT i.uuid,(SELECT json_agg(x.link)::text FROM ({ADDRESSES}) x) FROM items i
             WHERE i.uuid=ANY($1) AND i.kind='artist' AND {RECORD}"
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
        if let (Relation::Groups, Some(limit), true) = (relation, limit, offset < NEAR)
            && let Some(rows) = self.newest_of_many(id, limit, offset).await?
        {
            return Ok(rows);
        }
        let from = match relation {
            Relation::Groups => {
                "SELECT x.id,x.uuid AS mbid,x.date FROM items a
                 JOIN artist_credit_names c ON c.artist_id=a.id
                 JOIN albums d ON d.artist_credit_id=c.artist_credit_id
                 JOIN items x ON x.id=d.item_id
                 JOIN musicbrainz_records m ON m.item_id=x.id
                 WHERE a.uuid=$1 AND a.kind='artist' GROUP BY x.id,x.uuid,x.date"
            }
            Relation::Releases => {
                "SELECT x.id,x.uuid AS mbid,x.date FROM items g
                 JOIN releases d ON d.album_id=g.id
                 JOIN items x ON x.id=d.item_id
                 JOIN musicbrainz_records m ON m.item_id=x.id
                 WHERE g.uuid=$1 AND g.kind='album'"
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

    /// The newest release groups of an artist who has a great many, such as
    /// "Various Artists": every tenth one is theirs, so walking all of them by
    /// date finds a page long before theirs could be sorted. None for others.
    async fn newest_of_many(
        &self,
        id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Option<Vec<(i64, Value)>>> {
        let (artist, total): (Option<i32>, i64) = sqlx::query_as(
            "SELECT min(a.id),count(d.item_id) FROM items a
             JOIN artist_credit_names c ON c.artist_id=a.id
             JOIN albums d ON d.artist_credit_id=c.artist_credit_id
             WHERE a.uuid=$1 AND a.kind='artist'",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        let Some(artist) = artist.filter(|_| total >= MANY) else {
            return Ok(None);
        };
        // The inner query is one value per album, so the planner keeps to the
        // order of the index and stops at the end of the page.
        let page: Vec<Uuid> = sqlx::query_scalar(
            "SELECT x.uuid FROM items x WHERE x.kind='album' AND (
                 SELECT true FROM albums d
                 JOIN artist_credit_names c ON c.artist_credit_id=d.artist_credit_id
                 JOIN musicbrainz_records m ON m.item_id=d.item_id
                 WHERE d.item_id=x.id AND c.artist_id=$1 LIMIT 1)
             ORDER BY x.date DESC NULLS LAST,x.uuid LIMIT $2 OFFSET $3",
        )
        .bind(artist)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let mut docs = self.items("release-group", &page).await?;
        Ok(Some(
            page.iter()
                .filter_map(|id| docs.remove(id))
                .map(|doc| (total, record::summary("release-group", &doc)))
                .collect(),
        ))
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
                "SELECT a.uuid AS owner,x.id,x.uuid AS mbid,x.date FROM items a
                 JOIN artist_credit_names c ON c.artist_id=a.id
                 JOIN albums d ON d.artist_credit_id=c.artist_credit_id
                 JOIN items x ON x.id=d.item_id
                 JOIN musicbrainz_records m ON m.item_id=x.id
                 WHERE a.uuid=ANY($1) AND a.kind='artist' GROUP BY a.uuid,x.id,x.uuid,x.date"
            }
            Relation::Releases => {
                "SELECT g.uuid AS owner,x.id,x.uuid AS mbid,x.date FROM items g
                 JOIN releases d ON d.album_id=g.id
                 JOIN items x ON x.id=d.item_id
                 JOIN musicbrainz_records m ON m.item_id=x.id
                 WHERE g.uuid=ANY($1) AND g.kind='album'"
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
            "SELECT w.uuid,o.uuid,o.title,o.date,c.name,t.name
             FROM unnest($1::uuid[]) q(mbid)
             JOIN items w ON w.uuid=q.mbid AND w.kind='song'
             CROSS JOIN LATERAL (
                 SELECT r.id,r.uuid,r.title,r.date FROM items r
                 WHERE r.id IN (SELECT release_id FROM tracks WHERE song_id=w.id)
                   AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=r.id)
                 ORDER BY r.uuid LIMIT $2) o
             JOIN releases d ON d.item_id=o.id
             LEFT JOIN terms c ON c.id=d.country_id
             LEFT JOIN terms t ON t.id=d.status_id
             ORDER BY w.uuid,o.uuid",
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

    /// The document of an artist with only its relationships to other artists,
    /// which are a few among what can be thousands.
    pub(crate) async fn artist_relations(&self, id: Uuid) -> Result<Option<Value>> {
        let sql = format!(
            "SELECT {} FROM items i WHERE i.uuid=$1 AND i.kind='artist' AND {RECORD}",
            links_column(Only::Artists)
        );
        let found: Option<Option<String>> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(links) = found else {
            return Ok(None);
        };
        let links: Vec<Value> = parse_links(links)?
            .into_iter()
            .map(record::relation)
            .collect();
        Ok(Some(json!({ "relations": links })))
    }

    /// The artist and work links of records.
    async fn credit_links(&self, kind: &str, wanted: &[Uuid]) -> Result<Vec<Link>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {} FROM items i WHERE i.uuid=ANY($1) AND i.kind='{}' AND {RECORD}",
            links_column(Only::Credits),
            kinds::item_kind(kind)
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

    /// Records by kind, and the size of the database.
    pub(super) async fn stats(&self) -> Result<Value> {
        let types: Vec<(String, i64)> = sqlx::query_as(
            "SELECT i.kind::text,count(*) FROM musicbrainz_records m
             JOIN items i ON i.id=m.item_id GROUP BY i.kind ORDER BY i.kind",
        )
        .fetch_all(&self.pool)
        .await?;
        let bytes: i64 = sqlx::query_scalar("SELECT pg_database_size(current_database())")
            .fetch_one(&self.pool)
            .await?;
        let types: Vec<Value> = types
            .into_iter()
            .map(|(kind, records)| json!({"kind": kinds::of_item(&kind), "records": records}))
            .collect();
        Ok(json!({"storage": "postgres", "storage_bytes": bytes, "types": types}))
    }
}
