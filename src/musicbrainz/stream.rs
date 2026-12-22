//! Turn one MusicBrainz document into rows. Repeated copies of artists and
//! labels are skipped while reading, because each has a row of its own.
use crate::catalog::{lookup::name_key, store_search::split_featured};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
};
use uuid::Uuid;

type Text = Option<String>;

#[derive(Deserialize)]
struct Named {
    id: Uuid,
    #[serde(alias = "title", alias = "resource")]
    name: Text,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Alias {
    name: Text,
    sort_name: Text,
    locale: Text,
    #[serde(rename = "type")]
    category: Text,
    type_id: Text,
    primary: Option<bool>,
    begin: Text,
    end: Text,
    ended: Option<bool>,
}

#[derive(Deserialize)]
struct Tag {
    id: Text,
    disambiguation: Text,
    name: String,
    count: i32,
}

#[derive(Deserialize)]
struct Credit {
    name: Text,
    joinphrase: Text,
    artist: Named,
}

#[derive(Deserialize, Default)]
struct Span {
    begin: Text,
    end: Text,
    ended: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct Rating {
    value: Option<f32>,
    votes_count: Option<u32>,
}

#[derive(Deserialize, Default)]
struct Place {
    latitude: Option<f64>,
    longitude: Option<f64>,
}

#[derive(Deserialize, Default)]
struct Script {
    language: Text,
    script: Text,
}

#[derive(Deserialize, Default)]
struct Cover {
    count: Option<u32>,
    artwork: Option<bool>,
    front: Option<bool>,
    back: Option<bool>,
    darkened: Option<bool>,
}

#[derive(Deserialize)]
struct Event {
    date: Text,
    area: Option<Named>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Label {
    catalog_number: Text,
    label: Option<Named>,
}

#[derive(Deserialize)]
struct Disc {
    id: String,
    sectors: Option<u32>,
    offsets: Option<Vec<u32>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Track {
    id: Uuid,
    position: Option<u32>,
    number: Text,
    title: Text,
    length: Option<u32>,
    artist_credit: Option<Vec<Credit>>,
    recording: Doc,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Medium {
    id: Option<Uuid>,
    position: Option<u32>,
    title: Text,
    format: Text,
    format_id: Text,
    track_count: Option<u32>,
    track_offset: Option<u32>,
    discs: Option<Vec<Disc>>,
    pregap: Option<Track>,
    tracks: Option<Vec<Track>>,
    data_tracks: Option<Vec<Track>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Attribute {
    #[serde(rename = "type")]
    category: Text,
    type_id: Text,
    value: Text,
    value_id: Text,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Relation {
    #[serde(rename = "type")]
    category: Text,
    type_id: Text,
    direction: Text,
    target_type: Text,
    begin: Text,
    end: Text,
    ended: Option<bool>,
    attributes: Option<Vec<String>>,
    attribute_ids: Option<BTreeMap<String, String>>,
    attribute_values: Option<BTreeMap<String, String>>,
    attribute_credits: Option<BTreeMap<String, String>>,
    ordering_key: Option<u32>,
    source_credit: Text,
    target_credit: Text,
    area: Option<Named>,
    artist: Option<Named>,
    event: Option<Named>,
    genre: Option<Named>,
    instrument: Option<Named>,
    label: Option<Named>,
    place: Option<Named>,
    recording: Option<Named>,
    release: Option<Named>,
    #[serde(rename = "release_group", alias = "release-group")]
    release_group: Option<Named>,
    series: Option<Named>,
    url: Option<Named>,
    work: Option<Named>,
}

impl Relation {
    fn target(&self) -> Option<&Named> {
        [
            &self.area,
            &self.artist,
            &self.event,
            &self.genre,
            &self.instrument,
            &self.label,
            &self.place,
            &self.recording,
            &self.release,
            &self.release_group,
            &self.series,
            &self.url,
            &self.work,
        ]
        .into_iter()
        .flatten()
        .next()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Doc {
    id: Uuid,
    name: Text,
    title: Text,
    sort_name: Text,
    disambiguation: Text,
    annotation: Text,
    #[serde(rename = "type")]
    category: Text,
    type_id: Text,
    country: Text,
    first_release_date: Text,
    date: Text,
    artist_credit: Option<Vec<Credit>>,
    release_group: Option<Named>,
    aliases: Option<Vec<Alias>>,
    genres: Option<Vec<Tag>>,
    tags: Option<Vec<Tag>>,
    rating: Option<Rating>,
    life_span: Option<Span>,
    area: Option<Named>,
    begin_area: Option<Named>,
    end_area: Option<Named>,
    gender: Text,
    gender_id: Text,
    ipis: Option<Vec<String>>,
    isnis: Option<Vec<String>>,
    label_code: Option<u32>,
    #[serde(rename = "iso-3166-1-codes")]
    iso1: Option<Vec<String>>,
    #[serde(rename = "iso-3166-2-codes")]
    iso2: Option<Vec<String>>,
    #[serde(rename = "iso-3166-3-codes")]
    iso3: Option<Vec<String>>,
    address: Text,
    coordinates: Option<Place>,
    setlist: Text,
    time: Text,
    cancelled: Option<bool>,
    description: Text,
    primary_type: Text,
    primary_type_id: Text,
    secondary_types: Option<Vec<String>>,
    secondary_type_ids: Option<Vec<String>>,
    barcode: Text,
    asin: Text,
    packaging: Text,
    packaging_id: Text,
    status: Text,
    status_id: Text,
    quality: Text,
    text_representation: Option<Script>,
    release_events: Option<Vec<Event>>,
    label_info: Option<Vec<Label>>,
    cover_art_archive: Option<Cover>,
    media: Option<Vec<Medium>>,
    length: Option<u32>,
    video: Option<bool>,
    isrcs: Option<Vec<String>>,
    iswcs: Option<Vec<String>>,
    language: Text,
    languages: Option<Vec<String>>,
    attributes: Option<Vec<Attribute>>,
    relations: Option<Vec<Relation>>,
}

/// Values equal to the column default are left out of the row.
trait Blank {
    fn blank(&self) -> bool;
}
impl<T: Blank + ?Sized> Blank for &T {
    fn blank(&self) -> bool {
        (**self).blank()
    }
}
impl Blank for str {
    fn blank(&self) -> bool {
        self.is_empty()
    }
}
impl Blank for String {
    fn blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Blank for Vec<T> {
    fn blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Blank for Option<T> {
    fn blank(&self) -> bool {
        self.is_none()
    }
}
impl Blank for bool {
    fn blank(&self) -> bool {
        !self
    }
}
impl Blank for u32 {
    fn blank(&self) -> bool {
        *self == 0
    }
}

struct Row<'a>(&'a mut Vec<u8>);

impl<'a> Row<'a> {
    fn new(out: &'a mut Vec<u8>, head: &str) -> Self {
        out.extend_from_slice(head.as_bytes());
        Self(out)
    }
    fn set(&mut self, name: &str, value: impl Serialize + Blank) -> Result<()> {
        if !value.blank() {
            self.always(name, value)?;
        }
        Ok(())
    }
    fn always(&mut self, name: &str, value: impl Serialize) -> Result<()> {
        self.0.extend_from_slice(b",\"");
        self.0.extend_from_slice(name.as_bytes());
        self.0.extend_from_slice(b"\":");
        serde_json::to_writer(&mut *self.0, &value)?;
        Ok(())
    }
    fn end(self) {
        self.0.extend_from_slice(b"}\n");
    }
}

fn s(value: &Text) -> &str {
    value.as_deref().unwrap_or_default()
}

fn all<'a, T, U>(items: &'a Option<Vec<T>>, field: impl Fn(&'a T) -> U) -> Vec<U> {
    items.iter().flatten().map(field).collect()
}

/// A list of blanks says nothing. Leave it out, and read it back as blanks.
fn some<T: Blank>(items: Vec<T>) -> Vec<T> {
    if items.iter().all(Blank::blank) {
        Vec::new()
    } else {
        items
    }
}

/// Rows for each of the three tables.
#[derive(Default)]
pub(super) struct Rows {
    pub items: Vec<u8>,
    pub tracks: Vec<u8>,
    pub links: Vec<u8>,
    pub counts: [u64; 3],
}

/// Recordings already written in this import. A song on ten releases is
/// published ten times. The low half of an MBID is random enough to tell
/// tens of millions of them apart.
pub(super) struct Seen(Vec<Mutex<HashSet<u64>>>);

impl Default for Seen {
    fn default() -> Self {
        Self((0..64).map(|_| Mutex::default()).collect())
    }
}

impl Seen {
    fn insert(&self, id: Uuid) -> bool {
        let (high, low) = id.as_u64_pair();
        let key = low ^ high.rotate_left(17);
        self.0[(key % 64) as usize].lock().unwrap().insert(key)
    }
}

pub(super) struct Encoder<'a> {
    pub batch: Uuid,
    pub sequence: i64,
    pub seen: &'a Seen,
}

impl Encoder<'_> {
    pub fn encode(&self, out: &mut Rows, kind: &str, line: &[u8]) -> Result<()> {
        let doc: Doc = serde_json::from_slice(line)?;
        ensure!(!doc.id.is_nil(), "empty MusicBrainz identity");
        if kind == "recording" && !self.seen.insert(doc.id) {
            return Ok(());
        }
        self.item(out, kind, &doc, line.len() as u32)
    }

    fn head(&self) -> String {
        format!(
            "{{\"batch\":\"{}\",\"sequence\":{}",
            self.batch, self.sequence
        )
    }

    fn item(&self, out: &mut Rows, kind: &str, d: &Doc, bytes: u32) -> Result<()> {
        let title = d.title.as_deref().or(d.name.as_deref()).unwrap_or_default();
        let credit: String = all(&d.artist_credit, |c| {
            format!("{}{}", s(&c.name), s(&c.joinphrase))
        })
        .concat();
        let mut names = vec![title];
        names.extend(d.sort_name.as_deref());
        names.extend(d.aliases.iter().flatten().filter_map(|a| a.name.as_deref()));
        let description = [&d.disambiguation, &d.category, &d.primary_type, &d.country]
            .into_iter()
            .map(s)
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        let lower = title.to_lowercase();
        let (clean, _) = split_featured(&lower);

        out.counts[0] += 1;
        let mut r = Row::new(&mut out.items, &self.head());
        r.always("kind", kind)?;
        r.always("mbid", d.id)?;
        r.set("raw_bytes", bytes)?;
        r.set("title", title)?;
        r.set("name_key", name_key(&clean))?;
        r.set("sort_name", s(&d.sort_name))?;
        r.set("description", description)?;
        r.set("disambiguation", s(&d.disambiguation))?;
        r.set("annotation", s(&d.annotation))?;
        r.set("search_text", names.join("\n").to_lowercase())?;
        r.set(
            "date",
            d.first_release_date
                .as_deref()
                .or(d.date.as_deref())
                .unwrap_or_default(),
        )?;
        r.set("type", s(&d.category))?;
        r.set("type_id", s(&d.type_id))?;
        r.set("country", s(&d.country))?;
        r.set("credits", all(&d.artist_credit, |c| c.artist.id))?;
        r.set("credit_names", all(&d.artist_credit, |c| s(&c.name)))?;
        r.set(
            "credit_joins",
            some(all(&d.artist_credit, |c| s(&c.joinphrase))),
        )?;
        r.set("credit_key", name_key(&credit))?;
        r.set("album_group", d.release_group.as_ref().map(|g| g.id))?;

        r.set("alias_names", all(&d.aliases, |a| s(&a.name)))?;
        r.set("alias_sorts", some(all(&d.aliases, |a| s(&a.sort_name))))?;
        r.set("alias_locales", some(all(&d.aliases, |a| s(&a.locale))))?;
        r.set("alias_types", some(all(&d.aliases, |a| s(&a.category))))?;
        r.set("alias_type_ids", some(all(&d.aliases, |a| s(&a.type_id))))?;
        r.set(
            "alias_primary",
            all(&d.aliases, |a| a.primary.map_or(-1, i32::from)),
        )?;
        r.set("alias_begins", some(all(&d.aliases, |a| s(&a.begin))))?;
        r.set("alias_ends", some(all(&d.aliases, |a| s(&a.end))))?;
        r.set(
            "alias_ended",
            some(all(&d.aliases, |a| a.ended.unwrap_or_default())),
        )?;
        r.set("genre_names", all(&d.genres, |g| g.name.as_str()))?;
        r.set("genre_ids", all(&d.genres, |g| s(&g.id)))?;
        r.set("genre_counts", all(&d.genres, |g| g.count))?;
        r.set(
            "genre_notes",
            some(all(&d.genres, |g| s(&g.disambiguation))),
        )?;
        r.set("tag_names", all(&d.tags, |t| t.name.as_str()))?;
        r.set("tag_counts", all(&d.tags, |t| t.count))?;
        if let Some(rating) = &d.rating {
            r.set("rating", rating.value)?;
            r.set("votes", rating.votes_count)?;
        }

        if let Some(span) = &d.life_span {
            r.set("begin", s(&span.begin))?;
            r.set("end", s(&span.end))?;
            r.set("ended", span.ended.unwrap_or_default())?;
        }
        for (field, name, area) in [
            ("area", "area_name", &d.area),
            ("begin_area", "begin_area_name", &d.begin_area),
            ("end_area", "end_area_name", &d.end_area),
        ] {
            if let Some(area) = area {
                r.always(field, area.id)?;
                r.set(name, s(&area.name))?;
            }
        }
        r.set("gender", s(&d.gender))?;
        r.set("gender_id", s(&d.gender_id))?;
        r.set("ipis", all(&d.ipis, String::as_str))?;
        r.set("isnis", all(&d.isnis, String::as_str))?;
        r.set("label_code", d.label_code)?;
        r.set("iso1", all(&d.iso1, String::as_str))?;
        r.set("iso2", all(&d.iso2, String::as_str))?;
        r.set("iso3", all(&d.iso3, String::as_str))?;
        r.set("address", s(&d.address))?;
        if let Some(place) = &d.coordinates {
            r.set("latitude", place.latitude)?;
            r.set("longitude", place.longitude)?;
        }
        r.set("setlist", s(&d.setlist))?;
        r.set("time", s(&d.time))?;
        r.set("cancelled", d.cancelled.unwrap_or_default())?;
        r.set("about", s(&d.description))?;

        r.set("primary_type", s(&d.primary_type))?;
        r.set("primary_type_id", s(&d.primary_type_id))?;
        r.set("secondary_types", all(&d.secondary_types, String::as_str))?;
        r.set(
            "secondary_type_ids",
            all(&d.secondary_type_ids, String::as_str),
        )?;
        r.set("barcode", d.barcode.as_deref())?;
        r.set("asin", s(&d.asin))?;
        r.set("packaging", s(&d.packaging))?;
        r.set("packaging_id", s(&d.packaging_id))?;
        r.set("status", s(&d.status))?;
        r.set("status_id", s(&d.status_id))?;
        r.set("quality", s(&d.quality))?;
        let script = d.text_representation.as_ref();
        r.set(
            "language",
            script.map_or(s(&d.language), |t| s(&t.language)),
        )?;
        r.set("script", script.map_or("", |t| s(&t.script)))?;
        r.set("event_dates", all(&d.release_events, |e| s(&e.date)))?;
        r.set(
            "event_areas",
            all(&d.release_events, |e| {
                e.area.as_ref().map_or(Uuid::nil(), |a| a.id)
            }),
        )?;
        r.set(
            "event_area_names",
            all(&d.release_events, |e| {
                e.area.as_ref().map_or("", |a| s(&a.name))
            }),
        )?;
        r.set(
            "label_ids",
            all(&d.label_info, |l| {
                l.label.as_ref().map_or(Uuid::nil(), |l| l.id)
            }),
        )?;
        r.set(
            "label_names",
            all(&d.label_info, |l| {
                l.label.as_ref().map_or("", |l| s(&l.name))
            }),
        )?;
        r.set(
            "catalog_numbers",
            all(&d.label_info, |l| l.catalog_number.as_deref()),
        )?;
        if let Some(cover) = &d.cover_art_archive {
            r.set("cover_count", cover.count)?;
            r.set("cover_artwork", cover.artwork.unwrap_or_default())?;
            r.set("cover_front", cover.front.unwrap_or_default())?;
            r.set("cover_back", cover.back.unwrap_or_default())?;
            r.set("cover_darkened", cover.darkened.unwrap_or_default())?;
        }
        r.set("medium_ids", all(&d.media, |m| m.id.unwrap_or_default()))?;
        r.set(
            "medium_positions",
            all(&d.media, |m| m.position.unwrap_or_default()),
        )?;
        r.set("medium_titles", some(all(&d.media, |m| s(&m.title))))?;
        r.set("medium_formats", some(all(&d.media, |m| s(&m.format))))?;
        r.set(
            "medium_format_ids",
            some(all(&d.media, |m| s(&m.format_id))),
        )?;
        r.set(
            "medium_counts",
            all(&d.media, |m| m.track_count.unwrap_or_default()),
        )?;
        r.set("medium_offsets", all(&d.media, |m| m.track_offset))?;
        let discs: Vec<(u32, &Disc)> = d
            .media
            .iter()
            .flatten()
            .flat_map(|m| {
                m.discs
                    .iter()
                    .flatten()
                    .map(|disc| (m.position.unwrap_or_default(), disc))
            })
            .collect();
        r.set("disc_media", discs.iter().map(|d| d.0).collect::<Vec<_>>())?;
        r.set(
            "disc_ids",
            discs.iter().map(|d| d.1.id.as_str()).collect::<Vec<_>>(),
        )?;
        r.set(
            "disc_sectors",
            discs
                .iter()
                .map(|d| d.1.sectors.unwrap_or_default())
                .collect::<Vec<_>>(),
        )?;
        r.set(
            "disc_offsets",
            discs
                .iter()
                .map(|d| d.1.offsets.as_deref().unwrap_or_default())
                .collect::<Vec<_>>(),
        )?;

        r.set("length", d.length)?;
        r.set("video", d.video.unwrap_or_default())?;
        r.set("isrcs", all(&d.isrcs, String::as_str))?;
        r.set("iswcs", all(&d.iswcs, String::as_str))?;
        r.set("languages", all(&d.languages, String::as_str))?;
        r.set("attribute_types", all(&d.attributes, |a| s(&a.category)))?;
        r.set("attribute_type_ids", all(&d.attributes, |a| s(&a.type_id)))?;
        r.set("attribute_values", all(&d.attributes, |a| s(&a.value)))?;
        r.set(
            "attribute_value_ids",
            all(&d.attributes, |a| s(&a.value_id)),
        )?;
        r.end();

        for (ord, relation) in d.relations.iter().flatten().enumerate() {
            self.link(out, kind, d.id, ord as u32, relation)?;
        }
        for medium in d.media.iter().flatten() {
            let position = medium.position.unwrap_or_default();
            if let Some(track) = &medium.pregap {
                self.track(out, d.id, position, "pregap", track)?;
            }
            for track in medium.tracks.iter().flatten() {
                self.track(out, d.id, position, "track", track)?;
            }
            for track in medium.data_tracks.iter().flatten() {
                self.track(out, d.id, position, "data", track)?;
            }
        }
        Ok(())
    }

    fn track(
        &self,
        out: &mut Rows,
        release: Uuid,
        medium: u32,
        part: &str,
        t: &Track,
    ) -> Result<()> {
        out.counts[1] += 1;
        let mut r = Row::new(&mut out.tracks, &self.head());
        r.always("release", release)?;
        r.always("medium", medium)?;
        r.always("part", part)?;
        r.set("position", t.position)?;
        r.always("id", t.id)?;
        r.set("number", s(&t.number))?;
        r.set("title", s(&t.title))?;
        r.set("length", t.length)?;
        r.always("recording", t.recording.id)?;
        r.set("credits", all(&t.artist_credit, |c| c.artist.id))?;
        r.set("credit_names", all(&t.artist_credit, |c| s(&c.name)))?;
        r.set(
            "credit_joins",
            some(all(&t.artist_credit, |c| s(&c.joinphrase))),
        )?;
        r.end();
        if self.seen.insert(t.recording.id) {
            self.item(out, "recording", &t.recording, 0)?;
        }
        Ok(())
    }

    fn link(&self, out: &mut Rows, kind: &str, source: Uuid, ord: u32, l: &Relation) -> Result<()> {
        out.counts[2] += 1;
        let target = l.target();
        let pairs = |map: &Option<BTreeMap<String, String>>| -> (Vec<String>, Vec<String>) {
            map.iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.clone()))
                .unzip()
        };
        let mut r = Row::new(&mut out.links, &self.head());
        r.always("source_kind", kind)?;
        r.always("source", source)?;
        r.set("ord", ord)?;
        r.set("type", s(&l.category))?;
        r.set("type_id", s(&l.type_id))?;
        r.set("direction", s(&l.direction))?;
        r.set("target_kind", s(&l.target_type).replace('_', "-"))?;
        r.set("target", target.map(|t| t.id))?;
        r.set("target_name", target.map_or("", |t| s(&t.name)))?;
        r.set("begin", s(&l.begin))?;
        r.set("end", s(&l.end))?;
        r.set("ended", l.ended.unwrap_or_default())?;
        r.set("attributes", all(&l.attributes, String::as_str))?;
        r.set(
            "attribute_ids",
            all(&l.attributes, |name| {
                l.attribute_ids
                    .as_ref()
                    .and_then(|ids| ids.get(name))
                    .map_or("", String::as_str)
            }),
        )?;
        let (names, texts) = pairs(&l.attribute_values);
        r.set("value_names", names)?;
        r.set("value_texts", texts)?;
        let (names, texts) = pairs(&l.attribute_credits);
        r.set("credit_attributes", names)?;
        r.set("credit_texts", texts)?;
        r.set("ordering_key", l.ordering_key)?;
        r.set("source_credit", s(&l.source_credit))?;
        r.set("target_credit", s(&l.target_credit))?;
        r.end();
        Ok(())
    }
}
