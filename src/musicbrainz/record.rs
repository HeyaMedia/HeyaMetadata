//! Put a record back together from its rows, in the shape of the MusicBrainz
//! JSON API. Only the newest published version of a record counts.
use super::columnar::{Archived, ids};
use anyhow::Result;
use heya_metadata_api::ArtistRole;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

/// Keep the ID list of one query below ClickHouse's 256 KiB default.
const CHUNK: usize = 2048;
// Lookups by key are small. More threads only wait for each other.
const LOOKUP: &str = "max_threads=2,output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow";

type Texts = Vec<String>;

#[derive(Deserialize)]
pub(super) struct Link {
    pub(super) source: Uuid,
    pub(super) r#type: String,
    type_id: String,
    direction: String,
    pub(super) target_kind: String,
    pub(super) target: Uuid,
    pub(super) target_name: String,
    begin: String,
    end: String,
    ended: bool,
    attributes: Texts,
    attribute_ids: Texts,
    value_names: Texts,
    value_texts: Texts,
    credit_attributes: Texts,
    credit_texts: Texts,
    ordering_key: Option<u32>,
    source_credit: String,
    target_credit: String,
}

#[derive(Deserialize)]
pub(super) struct Track {
    pub(super) release: Uuid,
    medium: u32,
    part: String,
    position: u32,
    id: Uuid,
    number: String,
    title: String,
    length: Option<u32>,
    pub(super) recording: Uuid,
    credits: Vec<Uuid>,
    credit_names: Texts,
    credit_joins: Texts,
}

fn or_null(value: &str) -> Value {
    if value.is_empty() {
        Value::Null
    } else {
        value.into()
    }
}

fn at<'a>(row: &'a Value, name: &str, i: usize) -> &'a Value {
    row[name].get(i).unwrap_or(&Value::Null)
}

fn nullable(value: &Value) -> Value {
    if value.as_str() == Some("") {
        Value::Null
    } else {
        value.clone()
    }
}

fn blank(value: &Value) -> Value {
    if value.is_null() {
        "".into()
    } else {
        value.clone()
    }
}

fn len(row: &Value, name: &str) -> usize {
    row[name].as_array().map_or(0, Vec::len)
}

fn credit(ids: &Value, names: &Value, joins: &Value) -> Value {
    ids.as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, id)| {
            let name = names.get(i).cloned().unwrap_or_default();
            json!({
                "name": name,
                "joinphrase": blank(joins.get(i).unwrap_or(&Value::Null)),
                "artist": {"id": id, "name": name},
            })
        })
        .collect()
}

fn area(row: &Value, field: &str) -> Value {
    if row[field].is_null() {
        return Value::Null;
    }
    json!({"id": row[field], "name": row[format!("{field}_name")]})
}

/// The fields of one row, without its links and tracks.
pub(super) fn document(kind: &str, r: &Value) -> Value {
    let titled = matches!(kind, "release" | "release-group" | "recording" | "work");
    let mut doc = Map::new();
    let mut set = |name: &str, value: Value| {
        doc.insert(name.into(), value);
    };
    set("id", r["mbid"].clone());
    set(if titled { "title" } else { "name" }, r["title"].clone());
    set("disambiguation", r["disambiguation"].clone());
    set("annotation", nullable(&r["annotation"]));
    set(
        "aliases",
        (0..len(r, "alias_names"))
            .map(|i| {
                json!({
                    "name": at(r, "alias_names", i),
                    "sort-name": blank(at(r, "alias_sorts", i)),
                    "locale": nullable(at(r, "alias_locales", i)),
                    "type": nullable(at(r, "alias_types", i)),
                    "type-id": nullable(at(r, "alias_type_ids", i)),
                    "primary": at(r, "alias_primary", i).as_i64().filter(|n| *n >= 0).map(|n| n == 1),
                    "begin": nullable(at(r, "alias_begins", i)),
                    "end": nullable(at(r, "alias_ends", i)),
                    "ended": at(r, "alias_ended", i).as_bool().unwrap_or_default(),
                })
            })
            .collect(),
    );
    set(
        "genres",
        (0..len(r, "genre_names"))
            .map(|i| {
                json!({"id": at(r, "genre_ids", i), "name": at(r, "genre_names", i),
                    "count": at(r, "genre_counts", i), "disambiguation": blank(at(r, "genre_notes", i))})
            })
            .collect(),
    );
    set(
        "tags",
        (0..len(r, "tag_names"))
            .map(|i| json!({"name": at(r, "tag_names", i), "count": at(r, "tag_counts", i)}))
            .collect(),
    );
    if !matches!(kind, "release" | "release-group") {
        for (name, field) in [("type", "type"), ("type-id", "type_id")] {
            if kind != "recording" {
                set(name, nullable(&r[field]));
            }
        }
    }
    if matches!(
        kind,
        "artist" | "event" | "label" | "recording" | "release-group" | "work"
    ) {
        set(
            "rating",
            json!({"value": r["rating"], "votes-count": r["votes"]}),
        );
    }
    if matches!(kind, "area" | "artist" | "event" | "label" | "place") {
        set(
            "life-span",
            json!({"begin": nullable(&r["begin"]), "end": nullable(&r["end"]), "ended": r["ended"]}),
        );
    }
    if matches!(kind, "area" | "artist" | "label") {
        set("sort-name", r["sort_name"].clone());
    }
    if matches!(kind, "artist" | "label" | "place") {
        set("area", area(r, "area"));
    }
    if matches!(kind, "artist" | "label") {
        set("country", nullable(&r["country"]));
        set("ipis", r["ipis"].clone());
        set("isnis", r["isnis"].clone());
    }
    if matches!(kind, "release" | "release-group" | "recording") {
        set(
            "artist-credit",
            credit(&r["credits"], &r["credit_names"], &r["credit_joins"]),
        );
    }
    match kind {
        "artist" => {
            set("begin-area", area(r, "begin_area"));
            set("end-area", area(r, "end_area"));
            set("gender", nullable(&r["gender"]));
            set("gender-id", nullable(&r["gender_id"]));
        }
        "label" => set("label-code", r["label_code"].clone()),
        "area" => {
            for (name, field) in [
                ("iso-3166-1-codes", "iso1"),
                ("iso-3166-2-codes", "iso2"),
                ("iso-3166-3-codes", "iso3"),
            ] {
                if len(r, field) > 0 {
                    set(name, r[field].clone());
                }
            }
        }
        "place" => {
            set("address", r["address"].clone());
            set(
                "coordinates",
                if r["latitude"].is_null() {
                    Value::Null
                } else {
                    json!({"latitude": r["latitude"], "longitude": r["longitude"]})
                },
            );
        }
        "event" => {
            set("setlist", r["setlist"].clone());
            set("time", r["time"].clone());
            set("cancelled", r["cancelled"].clone());
        }
        "instrument" => set("description", r["about"].clone()),
        "release-group" => {
            set("first-release-date", r["date"].clone());
            set("primary-type", nullable(&r["primary_type"]));
            set("primary-type-id", nullable(&r["primary_type_id"]));
            set("secondary-types", r["secondary_types"].clone());
            set("secondary-type-ids", r["secondary_type_ids"].clone());
        }
        "recording" => {
            if r["date"] != "" {
                set("first-release-date", r["date"].clone());
            }
            set("length", r["length"].clone());
            set("video", r["video"].clone());
            set("isrcs", r["isrcs"].clone());
        }
        "work" => {
            set("iswcs", r["iswcs"].clone());
            set("language", nullable(&r["language"]));
            set("languages", r["languages"].clone());
            set(
                "attributes",
                (0..len(r, "attribute_types"))
                    .map(|i| {
                        json!({"type": at(r, "attribute_types", i),
                            "type-id": at(r, "attribute_type_ids", i),
                            "value": at(r, "attribute_values", i),
                            "value-id": at(r, "attribute_value_ids", i)})
                    })
                    .collect(),
            );
        }
        "release" => {
            set("date", r["date"].clone());
            set("country", nullable(&r["country"]));
            set("barcode", r["barcode"].clone());
            for (name, field) in [
                ("asin", "asin"),
                ("packaging", "packaging"),
                ("packaging-id", "packaging_id"),
                ("status", "status"),
                ("status-id", "status_id"),
            ] {
                set(name, nullable(&r[field]));
            }
            set("quality", r["quality"].clone());
            set(
                "text-representation",
                json!({"language": nullable(&r["language"]), "script": nullable(&r["script"])}),
            );
            set(
                "cover-art-archive",
                json!({"count": r["cover_count"], "artwork": r["cover_artwork"],
                    "front": r["cover_front"], "back": r["cover_back"], "darkened": r["cover_darkened"]}),
            );
            let nil = Uuid::nil().to_string();
            let named = |id: &Value, name: &Value| {
                if id.is_null() || id.as_str() == Some(&nil) {
                    Value::Null
                } else {
                    json!({"id": id, "name": name})
                }
            };
            set(
                "release-events",
                (0..len(r, "event_dates"))
                    .map(|i| {
                        json!({"date": at(r, "event_dates", i),
                            "area": named(at(r, "event_areas", i), at(r, "event_area_names", i))})
                    })
                    .collect(),
            );
            set(
                "label-info",
                (0..len(r, "label_ids"))
                    .map(|i| {
                        json!({"catalog-number": at(r, "catalog_numbers", i),
                            "label": named(at(r, "label_ids", i), at(r, "label_names", i))})
                    })
                    .collect(),
            );
            set(
                "media",
                (0..len(r, "medium_ids"))
                    .map(|i| {
                        let position = at(r, "medium_positions", i);
                        let discs: Value = (0..len(r, "disc_ids"))
                            .filter(|&d| at(r, "disc_media", d) == position)
                            .map(|d| {
                                let offsets = at(r, "disc_offsets", d);
                                json!({"id": at(r, "disc_ids", d), "sectors": at(r, "disc_sectors", d),
                                    "offset-count": offsets.as_array().map_or(0, Vec::len), "offsets": offsets})
                            })
                            .collect();
                        json!({
                            "id": at(r, "medium_ids", i), "position": position,
                            "title": blank(at(r, "medium_titles", i)),
                            "format": nullable(at(r, "medium_formats", i)),
                            "format-id": nullable(at(r, "medium_format_ids", i)),
                            "track-count": at(r, "medium_counts", i),
                            "track-offset": at(r, "medium_offsets", i),
                            "discs": discs, "tracks": [],
                        })
                    })
                    .collect(),
            );
        }
        _ => {}
    }
    Value::Object(doc)
}

pub(super) fn relation(link: Link) -> Value {
    let label = match link.target_kind.as_str() {
        "url" => "resource",
        "release" | "release-group" | "recording" | "work" => "title",
        _ => "name",
    };
    let map = |names: Texts, texts: Texts| names.into_iter().zip(texts).collect::<HashMap<_, _>>();
    let target_type = link.target_kind.replace('-', "_");
    let mut out = json!({
        "type": link.r#type, "type-id": link.type_id, "direction": link.direction,
        "target-type": target_type, "begin": or_null(&link.begin), "end": or_null(&link.end),
        "ended": link.ended,
        "attribute-ids": map(link.attributes.clone(), link.attribute_ids),
        "attributes": link.attributes,
        "attribute-values": map(link.value_names, link.value_texts),
        "source-credit": link.source_credit, "target-credit": link.target_credit,
    });
    if !link.credit_attributes.is_empty() {
        out["attribute-credits"] = json!(map(link.credit_attributes, link.credit_texts));
    }
    if let Some(key) = link.ordering_key {
        out["ordering-key"] = key.into();
    }
    let mut target = json!({"id": link.target});
    target[label] = link.target_name.into();
    out[target_type] = target;
    out
}

/// An artist relationship with the names as printed for it.
pub(super) fn role(link: Link) -> ArtistRole {
    let credited: HashMap<_, _> = link
        .credit_attributes
        .into_iter()
        .zip(link.credit_texts)
        .collect();
    ArtistRole {
        role: link.r#type,
        attributes: link
            .attributes
            .into_iter()
            .map(|name| match credited.get(&name) {
                Some(printed) if !printed.is_empty() => printed.clone(),
                _ => name,
            })
            .collect(),
        name: if link.target_credit.is_empty() {
            link.target_name
        } else {
            link.target_credit
        },
        artist: link.target,
    }
}

impl Archived {
    pub(super) async fn rows<T: serde::de::DeserializeOwned>(&self, sql: &str) -> Result<Vec<T>> {
        let sql = format!("{sql} SETTINGS {LOOKUP}");
        let text = self
            .db
            .query_with_limit(&sql, &[], vec![], 512 << 20)
            .await?;
        text.lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    /// The newest row of each record, by ID.
    pub(super) async fn items(&self, kind: &str, wanted: &[Uuid]) -> Result<HashMap<Uuid, Value>> {
        let mut found = HashMap::new();
        for chunk in wanted.chunks(CHUNK) {
            let rows: Vec<Value> = self
                .rows(&format!(
                    "SELECT * EXCEPT(search_text,name_key,credit_key,batch) FROM heya_mb_item
                     WHERE kind='{kind}' AND mbid IN ({}) AND batch IN ({})
                     ORDER BY sequence DESC LIMIT 1 BY mbid",
                    ids(chunk.iter().copied()),
                    self.batches
                ))
                .await?;
            for row in rows {
                if let Some(id) = row["mbid"].as_str().and_then(|id| id.parse().ok()) {
                    found.insert(id, row);
                }
            }
        }
        Ok(found)
    }

    /// Links belong to one version of a record. A newer version replaces all.
    pub(super) async fn relations(
        &self,
        kind: &str,
        items: &HashMap<Uuid, Value>,
    ) -> Result<HashMap<Uuid, Vec<Value>>> {
        let mut found: HashMap<Uuid, Vec<Value>> = HashMap::new();
        let keys: Vec<(Uuid, u64)> = items
            .iter()
            .map(|(id, row)| (*id, row["sequence"].as_u64().unwrap_or_default()))
            .collect();
        for chunk in keys.chunks(CHUNK) {
            let pairs: Vec<_> = chunk
                .iter()
                .map(|(id, n)| format!("('{id}',{n})"))
                .collect();
            let rows: Vec<Link> = self
                .rows(&format!(
                    "SELECT * EXCEPT(batch,sequence,source_kind,ord) FROM heya_mb_link
                     WHERE source_kind='{kind}' AND source IN ({}) AND batch IN ({})
                       AND (source,sequence) IN ({})
                     ORDER BY source,ord",
                    ids(chunk.iter().map(|(id, _)| *id)),
                    self.batches,
                    pairs.join(",")
                ))
                .await?;
            for row in rows {
                found.entry(row.source).or_default().push(relation(row));
            }
        }
        Ok(found)
    }

    /// Complete records with their links, without the tracks of a release.
    pub(super) async fn records(
        &self,
        kind: &str,
        wanted: &[Uuid],
    ) -> Result<HashMap<Uuid, Value>> {
        let items = self.items(kind, wanted).await?;
        let mut links = self.relations(kind, &items).await?;
        Ok(items
            .into_iter()
            .map(|(id, row)| {
                let links = links.remove(&id).unwrap_or_default();
                (id, assemble(kind, &row, links))
            })
            .collect())
    }

    pub async fn get(&self, kind: &str, id: Uuid) -> Result<Option<Value>> {
        let Some(mut doc) = self.records(kind, &[id]).await?.remove(&id) else {
            return Ok(None);
        };
        match kind {
            "release" => {
                let group = doc["release-group"]["id"]
                    .as_str()
                    .and_then(|id| id.parse::<Uuid>().ok());
                let (tracks, group) = tokio::try_join!(self.media(id), async {
                    match group {
                        Some(group) => self.items("release-group", &[group]).await,
                        None => Ok(HashMap::new()),
                    }
                })?;
                if let Some(row) = group.values().next() {
                    doc["release-group"] = document("release-group", row);
                }
                place_tracks(&mut doc, &tracks);
            }
            "recording" => {
                let releases = self.song_releases(&[id], 25).await?;
                doc["releases"] = releases.into_values().flatten().collect();
            }
            _ => {}
        }
        self.real_names(&mut doc).await?;
        Ok(Some(doc))
    }

    /// A credit can use another name. Add the one from the artist's record.
    async fn real_names(&self, doc: &mut Value) -> Result<()> {
        let mut wanted = BTreeSet::new();
        credited(doc, &mut |artist| {
            wanted.extend(artist["id"].as_str().and_then(|id| id.parse::<Uuid>().ok()));
        });
        if wanted.is_empty() {
            return Ok(());
        }
        let artists = self
            .items("artist", &wanted.into_iter().collect::<Vec<_>>())
            .await?;
        name_artists(doc, &artists);
        Ok(())
    }

    async fn media(&self, release: Uuid) -> Result<Vec<(u32, String, Value)>> {
        let tracks: Vec<Track> = self
            .rows(&format!(
                "SELECT * EXCEPT(batch,sequence) FROM heya_mb_track
                 WHERE release='{release}' AND batch IN ({}) AND sequence=(
                    SELECT max(sequence) FROM heya_mb_item
                    WHERE kind='release' AND mbid='{release}' AND batch IN ({}))
                 ORDER BY medium,position,id",
                self.batches, self.batches
            ))
            .await?;
        let songs: BTreeSet<Uuid> = tracks.iter().map(|t| t.recording).collect();
        let songs = self
            .records("recording", &songs.into_iter().collect::<Vec<_>>())
            .await?;
        Ok(tracks
            .into_iter()
            .map(|t| {
                debug_assert_eq!(t.release, release);
                self::track(t, &songs)
            })
            .collect())
    }

    /// The releases each recording is on, newest version only.
    pub(super) async fn song_releases(
        &self,
        songs: &[Uuid],
        each: usize,
    ) -> Result<HashMap<Uuid, Vec<Value>>> {
        #[derive(Deserialize)]
        struct On {
            recording: Uuid,
            release: Uuid,
            sequence: u64,
        }
        let mut found: HashMap<Uuid, Vec<Value>> = HashMap::new();
        if songs.is_empty() {
            return Ok(found);
        }
        let mut on: Vec<On> = Vec::new();
        for chunk in songs.chunks(CHUNK) {
            on.extend(
                self.rows::<On>(&format!(
                    "SELECT recording,release,max(sequence) AS sequence FROM heya_mb_track
                     WHERE recording IN ({}) AND batch IN ({})
                     GROUP BY recording,release ORDER BY release LIMIT {} BY recording",
                    ids(chunk.iter().copied()),
                    self.batches,
                    each * 2
                ))
                .await?,
            );
        }
        let releases: BTreeSet<Uuid> = on.iter().map(|o| o.release).collect();
        let items = self
            .items("release", &releases.into_iter().collect::<Vec<_>>())
            .await?;
        for on in on {
            let Some(row) = items
                .get(&on.release)
                .filter(|row| row["sequence"].as_u64() == Some(on.sequence))
            else {
                continue;
            };
            let list = found.entry(on.recording).or_default();
            if list.len() < each {
                list.push(on_release(on.release, row));
            }
        }
        Ok(found)
    }
}

/// A record with its links. A release names its group by ID.
pub(super) fn assemble(kind: &str, row: &Value, links: Vec<Value>) -> Value {
    let mut doc = document(kind, row);
    doc["relations"] = links.into();
    if kind == "release" {
        doc["release-group"] = json!({"id": row["album_group"]});
    }
    doc
}

/// One track with its disc and part, around its recording.
pub(super) fn track(t: Track, songs: &HashMap<Uuid, Value>) -> (u32, String, Value) {
    let song = songs
        .get(&t.recording)
        .cloned()
        .unwrap_or_else(|| json!({"id": t.recording, "title": t.title}));
    let track = json!({
        "id": t.id, "position": t.position, "number": t.number, "title": t.title,
        "length": t.length, "recording": song,
        "artist-credit": credit(&json!(t.credits), &json!(t.credit_names), &json!(t.credit_joins)),
    });
    (t.medium, t.part, track)
}

/// Put the tracks of a release on its discs.
pub(super) fn place_tracks(doc: &mut Value, tracks: &[(u32, String, Value)]) {
    for medium in doc["media"].as_array_mut().into_iter().flatten() {
        for (position, part, track) in tracks {
            if medium["position"] != *position {
                continue;
            }
            match part.as_str() {
                "pregap" => medium["pregap"] = track.clone(),
                "data" => match medium["data-tracks"].as_array_mut() {
                    Some(list) => list.push(track.clone()),
                    None => medium["data-tracks"] = json!([track]),
                },
                _ => {
                    if let Some(list) = medium["tracks"].as_array_mut() {
                        list.push(track.clone());
                    }
                }
            }
        }
    }
}

/// Visit every credited artist of a document.
pub(super) fn credited(value: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if key == "artist-credit" {
                    for credit in value.as_array_mut().into_iter().flatten() {
                        visit(&mut credit["artist"]);
                    }
                } else if matches!(
                    key.as_str(),
                    "media" | "tracks" | "data-tracks" | "pregap" | "recording" | "release-group"
                ) {
                    credited(value, visit);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                credited(item, visit);
            }
        }
        _ => {}
    }
}

/// Add what each credited artist's own record says.
pub(super) fn name_artists(doc: &mut Value, artists: &HashMap<Uuid, Value>) {
    credited(doc, &mut |artist| {
        if let Some(row) = artist["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .and_then(|id: Uuid| artists.get(&id))
        {
            artist["name"] = row["title"].clone();
            artist["sort-name"] = row["sort_name"].clone();
            artist["disambiguation"] = row["disambiguation"].clone();
            artist["type"] = nullable(&row["type"]);
            artist["country"] = nullable(&row["country"]);
        }
    });
}

/// A release in the list of a recording.
pub(super) fn on_release(id: Uuid, row: &Value) -> Value {
    json!({"id": id, "title": row["title"], "date": row["date"],
        "country": nullable(&row["country"]), "status": nullable(&row["status"])})
}

/// The short form in lists of albums and editions.
pub(super) fn summary(kind: &str, row: &Value) -> Value {
    let mut doc = document(kind, row);
    let keep: &[&str] = &[
        "id",
        "title",
        "artist-credit",
        "primary-type",
        "secondary-types",
        "first-release-date",
        "aliases",
        "date",
        "country",
        "disambiguation",
        "barcode",
        "status",
        "label-info",
    ];
    if let Some(map) = doc.as_object_mut() {
        map.retain(|key, value| keep.contains(&key.as_str()) && !value.is_null());
        if kind == "release-group" {
            map.insert("date".into(), row["date"].clone());
        }
    }
    doc
}
