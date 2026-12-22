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
        let Some(rows) = mirror
            .songs(
                wanted.as_ref().map_or(&query.query, |w| &w.title),
                wanted.as_ref().and_then(|w| w.artist.as_deref()),
                wanted.as_ref().and_then(|w| w.isrc.as_deref()),
                if judged { 500 } else { 20 },
            )
            .await?
        else {
            return Ok(None);
        };
        let count = rows.len();
        let found = json!({"recordings": rows, "count": count});
        return Ok(if judged {
            store_search::parse_musicbrainz(key, &found)
        } else {
            candidates::music(kind, &found)
        });
    }
    let rows = mirror.named(path, &query).await?;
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
            format!(
                "AND position({},{{artist:String}})>0",
                search::fold("JSONExtractRaw(summary,'artist-credit')")
            )
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT toString(mbid),title,date,summary {} {credited}
             ORDER BY {},{{year:String}}!='' AND left(date,4)!={{year:String}},lowerUTF8(title),mbid
             LIMIT 20 FORMAT JSONCompactEachRow",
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
        text.lines()
            .map(|line| {
                let (id, title, date, summary): (Uuid, String, String, String) =
                    serde_json::from_str(line)?;
                Ok(if summary.is_empty() {
                    json!({"id": id, "title": title, "date": date})
                } else {
                    serde_json::from_str(&summary)?
                })
            })
            .collect()
    }
}
