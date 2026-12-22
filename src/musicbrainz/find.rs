//! Answer name searches from our own copy of MusicBrainz. It holds every
//! record and takes in the hourly changes, so a search never goes out.
use super::columnar::Mirror;
use crate::{
    catalog::{
        candidates::{self, Choice, Query},
        lookup::name_key,
        music, search, store_search,
    },
    movies::SourceKey,
};
use anyhow::Result;
use serde_json::{Value, json};
use uuid::Uuid;

/// Whether our copy answers this search, now or once its song index is built.
pub(crate) fn searches(key: &SourceKey) -> bool {
    super::read_enabled()
        && key.provider == "musicbrainz"
        && key
            .kind
            .strip_prefix("search_")
            .is_some_and(|kind| music::endpoint(kind).is_some())
}

/// None when this is not a name search, or the copy is not available.
pub(crate) async fn results(key: &SourceKey) -> Result<Option<Vec<Choice>>> {
    let Some(kind) = key.kind.strip_prefix("search_") else {
        return Ok(None);
    };
    let Some((path, _)) = music::endpoint(kind).filter(|_| key.provider == "musicbrainz") else {
        return Ok(None);
    };
    let Ok(query) = serde_json::from_str::<Query>(&key.external) else {
        return Ok(None);
    };
    let Some(mirror) = Mirror::published().await?.filter(|m| m.has(path)) else {
        return Ok(None);
    };
    if kind == "recording" {
        let wanted = store_search::requested(key);
        let judged = store_search::judged(key);
        let rows = mirror
            .songs(
                wanted.as_ref().map_or(&query.query, |w| &w.title),
                wanted.as_ref().and_then(|w| w.artist.as_deref()),
                wanted.as_ref().and_then(|w| w.isrc.as_deref()),
                if judged { 500 } else { 20 },
            )
            .await?;
        let count = rows.len();
        let found = json!({"recordings": rows, "count": count});
        return Ok(if judged {
            store_search::parse_musicbrainz(key, &found)
        } else {
            candidates::music(kind, &found)
        });
    }
    let mut rows = mirror.named(path, &query).await?;
    // A rip's source tag hides the name. The untouched title has had its turn.
    let readings = query.store.as_ref().map(|wanted| &wanted.readings);
    for title in readings.into_iter().flatten() {
        if !rows.is_empty() {
            break;
        }
        let reading = Query {
            query: title.clone(),
            year: query.year,
            imdb: false,
            artist: query.artist.clone(),
            store: None,
        };
        rows = mirror.named(path, &reading).await?;
    }
    let mut found = json!({});
    found[format!("{path}s")] = Value::Array(rows);
    Ok(candidates::music(kind, &found))
}

impl Mirror {
    /// Records by title or alias. An album also needs its artist, when given.
    async fn named(&self, path: &str, query: &Query) -> Result<Vec<Value>> {
        let album = matches!(path, "release-group" | "release");
        let q = query.query.trim().to_lowercase();
        // MusicBrainz names a guest in the credit and not in the title.
        let q = if album {
            store_search::split_featured(&q).0
        } else {
            q
        };
        let artist = query.artist.as_deref().map(name_key).unwrap_or_default();
        let credited = if album && !artist.is_empty() {
            "AND position(credit_key,{artist:String})>0".to_owned()
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT mbid {} {credited}
             ORDER BY {},{{year:String}}!='' AND left(date,4)!={{year:String}},lowerUTF8(title),mbid
             LIMIT 20 FORMAT TSV",
            self.matching_names(&q),
            search::relevance(&q),
        );
        let text = self
            .db
            .query(
                &sql,
                &[
                    ("mb_kind", path),
                    ("q", &search::param(&q)),
                    ("anchor", search::anchor(&q)),
                    ("key", &name_key(&q)),
                    ("artist", &artist),
                    (
                        "year",
                        &query.year.map(|y| y.to_string()).unwrap_or_default(),
                    ),
                ],
                vec![],
            )
            .await?;
        let wanted: Vec<Uuid> = text.lines().filter_map(|id| id.parse().ok()).collect();
        let items = self.items(path, &wanted).await?;
        Ok(wanted
            .iter()
            .filter_map(|id| items.get(id))
            .map(|row| {
                let mut hit = super::record::summary(path, row);
                if !album {
                    hit["name"] = row["title"].clone();
                }
                hit
            })
            .collect())
    }

    /// Recordings by exact title and any of the artists, or by ISRC.
    async fn songs(
        &self,
        title: &str,
        artist: Option<&str>,
        isrc: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let artists = artist.map(store_search::artist_keys).unwrap_or_default();
        let (clean, _) = store_search::split_featured(&title.to_lowercase());
        let key = name_key(&clean);
        let filter = if isrc.is_some() {
            "has(isrcs,{isrc:String})"
        } else if key.is_empty() {
            return Ok(Vec::new());
        } else if artists.is_empty() {
            "name_key={key:String}"
        } else {
            "name_key={key:String}
             AND arrayExists(a->position(credit_key,a)>0,{artists:Array(String)})"
        };
        let list: Vec<_> = artists.iter().map(|name| format!("'{name}'")).collect();
        let text = self
            .db
            .query(
                &format!(
                    "SELECT mbid {} ORDER BY empty(isrcs),mbid LIMIT {limit} FORMAT TSV",
                    self.current_kind(filter, "'recording'")
                ),
                &[
                    ("key", &key),
                    ("isrc", isrc.unwrap_or_default()),
                    ("artists", &format!("[{}]", list.join(","))),
                ],
                vec![],
            )
            .await?;
        let wanted: Vec<Uuid> = text.lines().filter_map(|id| id.parse().ok()).collect();
        let (items, mut releases) = tokio::try_join!(
            self.records("recording", &wanted),
            self.song_releases(&wanted, 20)
        )?;
        Ok(wanted
            .iter()
            .filter_map(|id| {
                let mut song = items.get(id)?.clone();
                song["releases"] = releases.remove(id).unwrap_or_default().into();
                Some(song)
            })
            .collect())
    }
}
