//! Lookup and browse, and the shape that records have in answers.
use super::{Asked, Failure, Inc};
use crate::musicbrainz::{
    kinds,
    pg::{Mirror, Only, links_column},
    record,
};
use serde_json::{Map, Value, json};
use sqlx::AssertSqlSafe;
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

/// Linked records in a lookup, as at the original. Browsing gives the rest.
const LINKED: i64 = 25;

/// Drop what was not asked for.
fn trim(doc: &mut Value, inc: &Inc) {
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    for (field, names) in [
        ("aliases", ["aliases"].as_slice()),
        ("annotation", &["annotation"]),
        ("artist-credit", &["artist-credits"]),
        ("genres", &["genres"]),
        ("isrcs", &["isrcs"]),
        ("label-info", &["labels"]),
        ("media", &["media", "recordings", "discids"]),
        ("rating", &["ratings"]),
        ("release-group", &["release-groups"]),
        ("tags", &["tags"]),
    ] {
        if !names.iter().any(|name| inc.has(name)) {
            map.remove(field);
        }
    }
    for medium in map
        .get_mut("media")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        if !inc.has("recordings") {
            medium.remove("tracks");
        } else {
            medium.insert("track-offset".into(), 0.into());
        }
        if !inc.has("discids") {
            medium.remove("discs");
        }
        if medium.get("track-offset").is_some_and(Value::is_null) {
            medium.remove("track-offset");
        }
    }
}

/// Where a recording is on a release.
type Place = (
    Uuid,
    Uuid,
    i32,
    i32,
    Option<Uuid>,
    String,
    String,
    Option<i32>,
);

impl Mirror {
    async fn relations(
        &self,
        kind: &str,
        ids: &[Uuid],
        inc: &Inc,
    ) -> Result<HashMap<Uuid, Vec<Value>>, Failure> {
        let wanted = inc.linked();
        if wanted.is_empty() || ids.is_empty() {
            return Ok(HashMap::new());
        }
        // A well known artist has thousands of others.
        let only = if wanted.iter().all(|kind| matches!(*kind, "artist" | "url")) {
            Only::ArtistsAndAddresses
        } else {
            Only::All
        };
        let sql = format!(
            "SELECT i.uuid,{} FROM items i WHERE i.uuid=ANY($1) AND i.kind='{}'",
            links_column(only),
            kinds::item_kind(kind)
        );
        let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(ids)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(id, text)| {
                let links: Vec<record::Link> = match text {
                    Some(text) => serde_json::from_str(&text).map_err(anyhow::Error::from)?,
                    None => Vec::new(),
                };
                Ok((
                    id,
                    links
                        .into_iter()
                        .filter(|link| wanted.contains(&link.target_kind.as_str()))
                        .map(record::relation)
                        .collect(),
                ))
            })
            .collect()
    }

    /// Records with what `inc` asks for. A recording lists at most `each` of
    /// its releases.
    pub(super) async fn shaped(
        &self,
        kind: &str,
        ids: &[Uuid],
        inc: &Inc,
        each: i64,
    ) -> Result<HashMap<Uuid, Value>, Failure> {
        let mut docs: HashMap<Uuid, Value> = self
            .items(kind, ids)
            .await?
            .into_iter()
            .map(|(id, row)| {
                let mut doc = record::document(kind, &row);
                if kind == "release" {
                    doc["release-group"] = json!({"id": row["album_group"]});
                }
                trim(&mut doc, inc);
                (id, doc)
            })
            .collect();
        if kind == "release" && inc.has("release-groups") {
            let groups = self.groups_of(ids).await?;
            for doc in docs.values_mut() {
                let group = doc["release-group"]["id"]
                    .as_str()
                    .and_then(|id| id.parse::<Uuid>().ok())
                    .and_then(|id| groups.get(&id));
                if let Some(group) = group {
                    let mut group = group.clone();
                    trim(&mut group, &inc.nested());
                    doc["release-group"] = group;
                }
            }
        }
        if kind == "release" && inc.has("recordings") {
            let tracks = self.tracks(ids).await?;
            let songs: BTreeSet<Uuid> = tracks.iter().map(|track| track.recording).collect();
            let songs: Vec<Uuid> = songs.into_iter().collect();
            let songs: HashMap<Uuid, Value> = self
                .items("recording", &songs)
                .await?
                .into_iter()
                .map(|(id, row)| {
                    let mut doc = record::document("recording", &row);
                    trim(&mut doc, &inc.nested());
                    (id, doc)
                })
                .collect();
            let mut placed: HashMap<Uuid, Vec<_>> = HashMap::new();
            for track in tracks {
                let release = track.release;
                let mut track = record::track(track, &songs);
                trim(&mut track.2, inc);
                placed.entry(release).or_default().push(track);
            }
            for (id, doc) in &mut docs {
                record::place_tracks(doc, placed.get(id).map_or(&[], Vec::as_slice));
            }
        }
        self.real_names(&mut docs).await?;
        let mut links = self.relations(kind, ids, inc).await?;
        if !inc.linked().is_empty() {
            for (id, doc) in &mut docs {
                doc["relations"] = links.remove(id).unwrap_or_default().into();
            }
        }
        if kind == "recording" && inc.has("releases") {
            let mut on = Box::pin(self.appearances(ids, &inc.nested(), each)).await?;
            for (id, doc) in &mut docs {
                doc["releases"] = on.remove(id).unwrap_or_default().into();
            }
        }
        Ok(docs)
    }

    /// The releases of recordings. With `media`, each shows the disc and the
    /// track that the recording is.
    async fn appearances(
        &self,
        songs: &[Uuid],
        inc: &Inc,
        each: i64,
    ) -> Result<HashMap<Uuid, Vec<Value>>, Failure> {
        let places: Vec<Place> = sqlx::query_as(
            "SELECT w.uuid,o.uuid,m.position::int4,t.position::int4,t.uuid,
                 coalesce(t.number,t.position::text),coalesce(t.title,w.title),
                 nullif(coalesce(t.length_ms,s.length_ms),-1)::int4
             FROM unnest($1::uuid[]) q(mbid)
             JOIN items w ON w.uuid=q.mbid AND w.kind='song'
             LEFT JOIN songs s ON s.item_id=w.id
             CROSS JOIN LATERAL (
                 SELECT r.id,r.uuid,r.date FROM items r
                 WHERE r.id IN (SELECT release_id FROM tracks WHERE song_id=w.id)
                   AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=r.id)
                 ORDER BY nullif(r.date,'') NULLS LAST,r.uuid LIMIT $2) o
             JOIN tracks t ON t.song_id=w.id AND t.release_id=o.id
             JOIN discs m ON m.id=t.disc_id
             ORDER BY w.uuid,nullif(o.date,'') NULLS LAST,o.uuid,m.position,t.position",
        )
        .bind(songs)
        .bind(each)
        .fetch_all(&self.pool)
        .await?;
        let releases: BTreeSet<Uuid> = places.iter().map(|place| place.1).collect();
        let releases: Vec<Uuid> = releases.into_iter().collect();
        // The other tracks are not part of the answer.
        let mut outer = inc.clone();
        outer.0.remove("recordings");
        let docs = self.shaped("release", &releases, &outer, 0).await?;
        let mut found: HashMap<Uuid, Vec<Value>> = HashMap::new();
        for (song, release, disc, position, id, number, title, length) in places {
            let list = found.entry(song).or_default();
            if list.last().is_none_or(|last| last["id"] != json!(release)) {
                let Some(mut doc) = docs.get(&release).cloned() else {
                    continue;
                };
                if let Some(media) = doc.get_mut("media").and_then(Value::as_array_mut) {
                    media
                        .iter_mut()
                        .for_each(|medium| medium["tracks"] = json!([]));
                }
                list.push(doc);
            }
            let medium = list
                .last_mut()
                .and_then(|doc| doc.get_mut("media")?.as_array_mut())
                .and_then(|media| media.iter_mut().find(|medium| medium["position"] == disc));
            if let Some(medium) = medium
                && let Some(tracks) = medium["tracks"].as_array_mut()
            {
                tracks.push(json!({"id": id, "position": position, "number": number,
                    "title": title, "length": length}));
                if tracks.len() == 1 {
                    medium["track-offset"] = (position - 1).max(0).into();
                }
            }
        }
        for doc in found.values_mut().flatten() {
            if let Some(media) = doc.get_mut("media").and_then(Value::as_array_mut) {
                media.retain(|medium| medium["tracks"].as_array().is_some_and(|t| !t.is_empty()));
            }
        }
        Ok(found)
    }

    pub(super) async fn answer_lookup(
        &self,
        kind: &str,
        id: Uuid,
        inc: &Inc,
    ) -> Result<Value, Failure> {
        let mut doc = self
            .shaped(kind, &[id], inc, LINKED)
            .await?
            .remove(&id)
            .ok_or_else(Failure::missing)?;
        let nested = inc.nested();
        for (name, linked) in [
            ("release-groups", "release-group"),
            ("releases", "release"),
            ("recordings", "recording"),
        ] {
            let listed = match kind {
                "artist" => true,
                "label" | "release-group" => linked == "release",
                _ => false,
            };
            if listed && inc.has(name) {
                let (_, list) = self
                    .linked(linked, kind, id, &[], &[], &nested, LINKED, 0)
                    .await?;
                doc[name] = list.into();
            }
        }
        Ok(doc)
    }

    pub(super) async fn answer_isrc(&self, code: &str, inc: &Inc) -> Result<Value, Failure> {
        let code = code.to_uppercase();
        if code.len() != 12 || !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(Failure::bad("Invalid isrc."));
        }
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT i.uuid FROM songs s JOIN items i ON i.id=s.item_id
             WHERE s.isrcs @> ARRAY[$1]
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
             ORDER BY i.uuid LIMIT 100",
        )
        .bind(&code)
        .fetch_all(&self.pool)
        .await?;
        if ids.is_empty() {
            return Err(Failure::missing());
        }
        let mut docs = self.shaped("recording", &ids, inc, LINKED).await?;
        let list: Vec<Value> = ids.iter().filter_map(|id| docs.remove(id)).collect();
        Ok(json!({"isrc": code, "recordings": list}))
    }

    /// The records of `kind` that belong to another one, oldest first, with how
    /// many there are.
    #[allow(clippy::too_many_arguments)]
    async fn linked(
        &self,
        kind: &str,
        by: &str,
        id: Uuid,
        types: &[String],
        statuses: &[String],
        inc: &Inc,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Value>), Failure> {
        let (table, _) = kinds::table(kind).ok_or_else(Failure::missing)?;
        let parent: Option<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT i.id FROM items i WHERE i.uuid=$1 AND i.kind='{}'
             AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)",
            kinds::item_kind(by)
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let parent = parent.ok_or_else(Failure::missing)?;
        let belongs = match by {
            "artist" => {
                "d.artist_credit_id IN (SELECT c.artist_credit_id FROM artist_credit_names c
                 WHERE c.artist_id=$1)"
            }
            "release-group" => "d.album_id=$1",
            "label" => {
                "d.item_id IN (SELECT l.release_id FROM release_labels l WHERE l.label_id=$1)"
            }
            "recording" => "d.item_id IN (SELECT t.release_id FROM tracks t WHERE t.song_id=$1)",
            _ => return Err(Failure::missing()),
        };
        let typed = "EXISTS (SELECT 1 FROM terms t WHERE lower(t.name)=ANY($2)
                     AND (t.id=g.type_id OR t.id=ANY(g.other_type_ids)))";
        let mut wanted = String::new();
        if !types.is_empty() {
            wanted = if kind == "release" {
                format!(
                    " AND EXISTS (SELECT 1 FROM albums g WHERE g.item_id=d.album_id AND {typed})"
                )
            } else {
                format!(
                    " AND EXISTS (SELECT 1 FROM albums g WHERE g.item_id=d.item_id AND {typed})"
                )
            };
        }
        if !statuses.is_empty() {
            wanted += " AND EXISTS (SELECT 1 FROM terms t WHERE t.id=d.status_id
                        AND lower(t.name)=ANY($3))";
        }
        let from = format!(
            "FROM {table} d JOIN items x ON x.id=d.item_id
             WHERE {belongs}{wanted}
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=x.id)"
        );
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT x.uuid,count(*) OVER () {from}
             ORDER BY nullif(x.date,'') NULLS LAST,x.uuid LIMIT $4 OFFSET $5"
        )))
        .persistent(false)
        .bind(parent)
        .bind(types)
        .bind(statuses)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        // Behind the end the count is still the count.
        let total = match rows.first() {
            Some((_, total)) => *total,
            None if offset == 0 => 0,
            None => {
                sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) {from}")))
                    .persistent(false)
                    .bind(parent)
                    .bind(types)
                    .bind(statuses)
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        let ids: Vec<Uuid> = rows.into_iter().map(|(id, _)| id).collect();
        let mut docs = self.shaped(kind, &ids, inc, 0).await?;
        Ok((total, ids.iter().filter_map(|id| docs.remove(id)).collect()))
    }

    pub(super) async fn answer_browse(
        &self,
        kind: &str,
        asked: &Asked,
        inc: &Inc,
        limit: i64,
        offset: i64,
    ) -> Result<Value, Failure> {
        let parents: &[&str] = match kind {
            "release-group" | "recording" => &["artist"],
            "release" => &["artist", "label", "recording", "release-group"],
            _ => &[],
        };
        let given: Vec<&String> = asked
            .keys()
            .filter(|name| {
                !["fmt", "inc", "limit", "offset", "type", "status"].contains(&name.as_str())
            })
            .collect();
        let [by] = given.as_slice() else {
            return Err(Failure::bad("give either a query or one linked record"));
        };
        if !parents.contains(&by.as_str()) {
            return Err(Failure::bad(format!("{by} is not supported for {kind}")));
        }
        let id: Uuid = asked[*by]
            .parse()
            .map_err(|_| Failure::bad("Invalid mbid."))?;
        let names = |name: &str| -> Vec<String> {
            asked
                .get(name)
                .into_iter()
                .flat_map(|text| text.split('|'))
                .map(str::to_lowercase)
                .filter(|text| !text.is_empty())
                .collect()
        };
        let (types, statuses) = (names("type"), names("status"));
        if kind == "recording" && !types.is_empty() || kind != "release" && !statuses.is_empty() {
            return Err(Failure::bad(format!("{kind} has no such filter")));
        }
        let (total, list) = self
            .linked(kind, by, id, &types, &statuses, inc, limit, offset)
            .await?;
        let mut answer = Map::new();
        answer.insert(format!("{kind}s"), list.into());
        answer.insert(format!("{kind}-count"), total.into());
        answer.insert(format!("{kind}-offset"), offset.into());
        Ok(answer.into())
    }
}
