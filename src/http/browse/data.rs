use crate::{
    archive::{self, ClickHouse},
    catalog::{
        model::{Detail, Image, Rating},
        search,
    },
    musicbrainz::{ArtistPreview, Mirror},
};
use anyhow::{Context, Result};
use serde::Deserialize;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

mod results;
mod served;

const INDEX: &str = concat!(
    include_str!("saved.sql"),
    include_str!("tree.sql"),
    include_str!("index.sql")
);
const FAMILY: &str = concat!(
    include_str!("scope.sql"),
    include_str!("tree.sql"),
    include_str!("family.sql")
);

// The archive read has already applied scope.sql. Expanding its JSON view
// in a lateral join for every relative repeatedly spills the same rows.
// This CTE is restricted to that transaction's documents, never the full
// PostgreSQL projection table used by the standalone storage mode.
const ARCHIVED_FAMILY: &str = concat!(
    "WITH RECURSIVE projection AS MATERIALIZED (
        SELECT entity_id,language,body,links FROM heya_read.projection
    ), saved AS MATERIALIZED (
        SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,e.kind,p.language
        FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
        ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
    )\n",
    include_str!("tree.sql"),
    include_str!("family.sql")
);

#[derive(sqlx::FromRow)]
pub struct Tile {
    pub id: Uuid,
    #[sqlx(default)]
    pub mbid: Option<Uuid>,
    #[sqlx(skip)]
    pub artist_preview: ArtistPreview,
    pub kind: String,
    pub title: String,
    pub year: Option<String>,
    pub sort_date: Option<String>,
    pub detail: Option<Json<Detail>>,
    /// Read from the row instead of `detail` when records are not copied.
    #[sqlx(default)]
    pub summary: Option<String>,
    #[sqlx(default)]
    pub popularity: Option<f64>,
    pub overview: Option<String>,
    pub genres: Option<Json<Vec<String>>>,
    pub ratings: Option<Json<Vec<Rating>>>,
    pub art: Json<Vec<Image>>,
    pub providers: i64,
    pub total: i64,
}

impl Tile {
    /// The short line that the kind of record adds, such as a running time.
    pub(super) fn summary(&self) -> Option<String> {
        self.summary
            .clone()
            .or_else(|| self.detail.as_deref().and_then(super::summary))
    }
    pub(super) fn popularity(&self) -> f64 {
        match self.detail.as_deref() {
            Some(Detail::Movie(f)) => f.popularity,
            _ => self.popularity,
        }
        .unwrap_or_default()
    }
    pub(super) fn href(&self) -> String {
        if self.kind == "artist"
            || self.kind == "release_group" && crate::musicbrainz::read_enabled()
        {
            format!("/catalog/{}", self.mbid.unwrap_or(self.id))
        } else {
            format!("/catalog/{}", self.id)
        }
    }
}

pub async fn tiles(pool: &PgPool, f: &super::Filters, artist_images: bool) -> Result<Vec<Tile>> {
    let aliases = async {
        if !f.q.trim().is_empty() && matches!(f.group.as_str(), "" | "anime") {
            search::series_aliases(pool, &f.q).await
        } else {
            Ok(Vec::new())
        }
    };
    if archive::catalog_enabled() {
        let directory = async {
            if f.group == "music"
                || f.group.is_empty()
                    && !f.q.is_empty()
                    && f.genre.is_empty()
                    && matches!(f.provider.as_str(), "" | "musicbrainz")
            {
                Mirror::published(pool).await.unwrap_or_else(|error| {
                    tracing::warn!(%error, "MusicBrainz catalogue unavailable");
                    None
                })
            } else {
                None
            }
        };
        let (aliases, mirror) = tokio::join!(aliases, directory);
        let aliases = aliases?;
        let query = search::Query {
            q: &f.q,
            series: &aliases,
            group: &f.group,
            provider: &f.provider,
            genre: &f.genre,
            // The browser searches top-level records. The API and the
            // MusicBrainz directory can still target albums and tracks.
            kinds: match f.group.as_str() {
                "" if !f.q.is_empty() => &[
                    "artist",
                    "movie",
                    "tv",
                    "anime",
                    "person",
                    "book",
                    "audiobook",
                ],
                "books" => &["book", "audiobook"],
                "music" if !f.q.is_empty() => &["artist"],
                "tv" if !f.q.is_empty() => &["tv"],
                "anime" if !f.q.is_empty() => &["anime"],
                _ => &[],
            },
            browse: true,
            sort: &f.sort,
            limit: f.limit(),
            offset: f.offset,
            ..Default::default()
        };
        let mut tiles = query_tiles(query, mirror.as_ref()).await?;
        if artist_images && let Some(mirror) = mirror {
            fill_artists(&mut tiles, &mirror).await;
        }
        return Ok(tiles);
    }
    let aliases = aliases.await?;
    Ok(sqlx::query_as(INDEX)
        .bind(f.q.trim().to_lowercase())
        .bind(&f.group)
        .bind(&f.provider)
        .bind(&f.sort)
        .bind(f.limit())
        .bind(f.offset)
        .bind(aliases)
        .bind(crate::catalog::lookup::name_key(&f.q))
        .bind(f.genre.to_lowercase())
        .fetch_all(pool)
        .await?)
}

#[derive(Deserialize)]
struct Display {
    detail: Option<Detail>,
    overview: Option<String>,
    genres: Option<Vec<String>>,
    ratings: Option<Vec<Rating>>,
    #[serde(default)]
    artwork: Vec<Image>,
}

pub(super) async fn published_tiles(query: search::Query<'_>) -> Result<Vec<Tile>> {
    query_tiles(query, None).await
}

async fn query_tiles(mut query: search::Query<'_>, mirror: Option<&Mirror>) -> Result<Vec<Tile>> {
    let db = ClickHouse::connect()?;
    query.language = "en-US";
    let page = results::page(&db, query, mirror).await?;
    if page.data.is_empty() {
        return Ok(Vec::new());
    }
    if crate::catalog::served::ON {
        return served::tiles(page).await;
    }
    let ids = search::editions(page.data.iter().filter_map(search::Row::edition));
    let mut details = std::collections::HashMap::new();
    if !ids.is_empty() {
        let response = db
            .query(
                &format!(
                    "SELECT entity_id,language,body FROM heya_catalog
            WHERE deleted=0 AND {ids} FORMAT JSONCompactEachRow"
                ),
                &[],
                vec![],
            )
            .await?;
        for line in response.lines() {
            let (id, language, body): (Uuid, String, String) = serde_json::from_str(line)?;
            details.insert((id, language), serde_json::from_str::<Display>(&body)?);
        }
    }
    let mut tiles = Vec::new();
    for row in page.data {
        let id = row
            .id
            .or(row.musicbrainz)
            .context("missing catalog tile identifier")?;
        let display = match row.edition() {
            // A record can retire between the summary and detail queries.
            Some((id, _)) => match details.remove(&(id, row.language)) {
                Some(display) => display,
                None => continue,
            },
            None => Display {
                detail: None,
                overview: None,
                genres: None,
                ratings: None,
                artwork: if row.photo.is_empty() {
                    Vec::new()
                } else {
                    vec![crate::catalog::screen::image(
                        "tmdb",
                        if row.kind == "person" {
                            "profile"
                        } else {
                            "poster"
                        },
                        row.photo,
                        &serde_json::Value::Null,
                    )]
                },
            },
        };
        tiles.push(Tile {
            id,
            mbid: row.musicbrainz,
            artist_preview: ArtistPreview::default(),
            kind: row.kind,
            title: row.title,
            year: row.date.get(..4).map(str::to_owned),
            sort_date: (!row.sort_date.is_empty()).then_some(row.sort_date),
            detail: display.detail.map(Json),
            summary: None,
            popularity: None,
            overview: display.overview,
            genres: display.genres.map(Json),
            ratings: display.ratings.map(Json),
            art: Json(display.artwork),
            providers: row.providers,
            total: page.total,
        });
    }
    Ok(tiles)
}

// Avoid reading artist documents on each keystroke. Only the displayed cards
// with no usable artwork need the extra batch, never the entire result window.
async fn fill_artists(tiles: &mut [Tile], mirror: &Mirror) {
    let artists: Vec<_> = tiles
        .iter()
        .filter(|t| t.kind == "artist" && super::cover(&t.art).is_none())
        .filter_map(|t| t.mbid)
        .collect();
    if artists.is_empty() {
        return;
    }
    let lookup = mirror.artist_previews(&artists);
    match tokio::time::timeout(std::time::Duration::from_millis(650), lookup).await {
        Ok(Ok(hints)) => {
            for tile in tiles {
                if let Some(hint) = tile.mbid.and_then(|id| hints.get(&id)) {
                    tile.artist_preview = *hint;
                }
            }
        }
        Ok(Err(error)) => tracing::warn!(%error, "artist previews unavailable"),
        Err(_) => tracing::debug!("artist preview lookup timed out"),
    }
}

pub(super) async fn artwork(
    db: &ClickHouse,
    ids: &[(Uuid, String)],
) -> Result<std::collections::HashMap<Uuid, Vec<Image>>> {
    let mut art = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(art);
    }
    if crate::catalog::served::ON {
        return served::art(&ids.iter().map(|i| i.0).collect::<Vec<_>>()).await;
    }
    let keys = search::editions(ids.iter().map(|(id, lang)| (*id, lang.as_str())));
    let response = db
        .query(
            &format!(
                "SELECT entity_id,JSONExtractRaw(body,'artwork') FROM heya_catalog
         WHERE deleted=0 AND {keys} FORMAT JSONCompactEachRow"
            ),
            &[],
            vec![],
        )
        .await?;
    for line in response.lines() {
        let (id, images): (Uuid, String) = serde_json::from_str(line)?;
        if !images.is_empty() {
            art.insert(id, serde_json::from_str(&images)?);
        }
    }
    Ok(art)
}

#[derive(sqlx::FromRow)]
pub struct Node {
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub date: Option<String>,
    pub detail: Option<Json<Detail>>,
    pub depth: i32,
    pub path: Vec<Uuid>,
    pub art: Option<Json<Image>>,
    pub musicbrainz: Option<String>,
}

impl Node {
    pub fn cover(&self) -> Option<String> {
        self.art.as_deref().and_then(super::thumbnail).or_else(|| {
            super::sections::archive(&self.kind, "musicbrainz", self.musicbrainz.as_deref()?)
        })
    }
}

pub async fn family(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Node>> {
    // Bound the ClickHouse read by the same typed path the page uses.
    // A cast member or collection does not need its parents' entire graph.
    let (mut snapshot, query) = if archive::catalog_enabled() {
        const IDS: &str = concat!(
            include_str!("scope.sql"),
            " SELECT id FROM saved LIMIT 4001"
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(IDS).bind(id).fetch_all(pool).await?;
        if ids.len() > 4000 {
            return Err(sqlx::Error::Protocol(
                "catalog relationship scope too large".into(),
            ));
        }
        (archive::catalog::scope(pool, &ids).await?, ARCHIVED_FAMILY)
    } else {
        (pool.begin().await?, FAMILY)
    };
    sqlx::query_as(query)
        .bind(id)
        .fetch_all(&mut *snapshot)
        .await
}
