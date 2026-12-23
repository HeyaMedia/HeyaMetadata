//! Answer name searches from our own copy of MusicBrainz. It holds every
//! record and takes in the hourly changes, so a search never goes out.
use super::{pg::Mirror, search::Find};
use crate::{
    catalog::{
        candidates::{self, Choice, Query},
        lookup::name_key,
        music, store_search,
    },
    movies::SourceKey,
};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Whether our copy answers this search.
pub(crate) fn searches(key: &SourceKey) -> bool {
    key.provider == "musicbrainz"
        && key
            .kind
            .strip_prefix("search_")
            .is_some_and(|kind| music::endpoint(kind).is_some())
}

/// None when this is not a name search, or the copy is not available.
pub(crate) async fn results(pool: &PgPool, key: &SourceKey) -> Result<Option<Vec<Choice>>> {
    let Some(kind) = key.kind.strip_prefix("search_") else {
        return Ok(None);
    };
    let Some((path, _)) = music::endpoint(kind).filter(|_| key.provider == "musicbrainz") else {
        return Ok(None);
    };
    let Ok(query) = serde_json::from_str::<Query>(&key.external) else {
        return Ok(None);
    };
    let Some(mirror) = Mirror::published(pool).await?.filter(|m| m.has(path)) else {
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
                wanted.as_ref().and_then(|w| w.duration_ms),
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

/// Fill saved answers that hold only identities, with one statement for each
/// kind. A record that has since gone keeps its place with no title.
pub(crate) async fn hydrate(pool: &PgPool, choices: &mut [Choice]) -> Result<()> {
    let mbid = |c: &Choice| {
        c.ids
            .get("musicbrainz")
            .and_then(|v| Uuid::parse_str(v).ok())
    };
    let mut wanted = std::collections::BTreeMap::<String, Vec<Uuid>>::new();
    for choice in choices.iter().filter(|c| c.title.is_empty()) {
        if let Some(id) = mbid(choice) {
            wanted.entry(choice.kind.clone()).or_default().push(id);
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let Some(mirror) = Mirror::published(pool).await? else {
        return Ok(());
    };
    for (kind, ids) in wanted {
        let Some((path, _)) = music::endpoint(&kind) else {
            continue;
        };
        let mut found = json!({});
        found[format!("{path}s")] = Value::Array(mirror.hits(path, &ids).await?);
        let found = candidates::music(&kind, &found).unwrap_or_default();
        for choice in choices.iter_mut().filter(|c| c.kind == kind) {
            if let Some(full) = found.iter().find(|f| f.ids == choice.ids) {
                choice.title.clone_from(&full.title);
                choice.date.clone_from(&full.date);
                choice.artist.clone_from(&full.artist);
                choice.duration_ms = full.duration_ms;
            }
        }
    }
    Ok(())
}

impl Mirror {
    /// Records as a search names them, in the order asked for.
    async fn hits(&self, path: &str, wanted: &[Uuid]) -> Result<Vec<Value>> {
        let items = self.items(path, wanted).await?;
        let album = matches!(path, "release-group" | "release");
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
        let artist = query
            .artist
            .as_deref()
            .filter(|name| !name_key(name).is_empty())
            .map(str::to_lowercase)
            .unwrap_or_default();
        let kinds = [path];
        let found = self
            .find(&Find {
                q: &q,
                kinds: &kinds,
                prefer_year: query.year,
                credited: if album { &artist } else { "" },
                limit: 20,
                ..Default::default()
            })
            .await?;
        let wanted: Vec<Uuid> = found.iter().map(|m| m.mbid).collect();
        self.hits(path, &wanted).await
    }

    /// Recordings by exact title and any of the artists, or by ISRC. Those
    /// closest in length come first, so a limit keeps the likely ones.
    async fn songs(
        &self,
        title: &str,
        artist: Option<&str>,
        isrc: Option<&str>,
        length: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Value>> {
        let artists = artist.map(store_search::artist_keys).unwrap_or_default();
        let (clean, _) = store_search::split_featured(&title.to_lowercase());
        let wanted: Vec<Uuid> = if let Some(isrc) = isrc {
            sqlx::query_scalar(
                "SELECT i.uuid FROM songs s JOIN items i ON i.id=s.item_id
                 WHERE s.isrcs @> ARRAY[$1]
                   AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
                 ORDER BY i.uuid LIMIT $2",
            )
            .bind(isrc)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        } else if name_key(&clean).is_empty() {
            return Ok(Vec::new());
        } else {
            sqlx::query_scalar(
                "SELECT i.uuid FROM items i JOIN songs s ON s.item_id=i.id
                 WHERE i.kind='song' AND fold(i.title)=fold($1)
                   AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
                   AND (cardinality($3::text[])=0 OR EXISTS (SELECT 1 FROM (
                        SELECT fold(string_agg(c.name||coalesce(c.join_phrase,''),'' ORDER BY c.position)) AS credit
                        FROM artist_credit_names c WHERE c.artist_credit_id=s.artist_credit_id) n,
                        unnest($3::text[]) a WHERE strpos(n.credit,fold(a))>0))
                 ORDER BY s.isrcs IS NULL,abs(s.length_ms-$4) NULLS LAST,i.uuid
                 LIMIT $2",
            )
            .bind(&clean)
            .bind(limit)
            .bind(&artists)
            .bind(length)
            .fetch_all(&self.pool)
            .await?
        };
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

    /// The releases with a barcode.
    #[allow(dead_code)] // For the matcher.
    pub(crate) async fn by_barcode(&self, barcode: &str) -> Result<Vec<Value>> {
        let wanted: Vec<Uuid> = sqlx::query_scalar(
            "SELECT i.uuid FROM releases r JOIN items i ON i.id=r.item_id
             WHERE r.barcode=$1
               AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
             ORDER BY i.uuid LIMIT 100",
        )
        .bind(barcode)
        .fetch_all(&self.pool)
        .await?;
        self.hits("release", &wanted).await
    }

    /// The releases with a disc of this ID.
    #[allow(dead_code)] // For the matcher.
    pub(crate) async fn by_disc_id(&self, code: &str) -> Result<Vec<Value>> {
        let wanted: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT i.uuid FROM disc_ids d JOIN discs m ON m.id=d.disc_id
             JOIN items i ON i.id=m.release_id
             WHERE d.code=$1
               AND EXISTS (SELECT 1 FROM musicbrainz_records r WHERE r.item_id=i.id)
             ORDER BY i.uuid LIMIT 100",
        )
        .bind(code)
        .fetch_all(&self.pool)
        .await?;
        self.hits("release", &wanted).await
    }
}
