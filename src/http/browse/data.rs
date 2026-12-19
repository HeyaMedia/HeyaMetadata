use crate::{
    archive::{self, ClickHouse},
    catalog::{
        model::{Detail, Image, Rating},
        search,
    },
    musicbrainz::Mirror,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

mod results;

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

#[derive(sqlx::FromRow)]
pub struct Tile {
    pub id: Uuid,
    #[sqlx(default)]
    pub mbid: Option<Uuid>,
    pub kind: String,
    pub title: String,
    pub year: Option<String>,
    pub sort_date: Option<String>,
    pub detail: Option<Json<Detail>>,
    pub overview: Option<String>,
    pub genres: Option<Json<Vec<String>>>,
    pub ratings: Option<Json<Vec<Rating>>>,
    pub art: Json<Vec<Image>>,
    pub providers: i64,
    pub total: i64,
}

impl Tile {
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

pub async fn tiles(pool: &PgPool, f: &super::Filters) -> Result<Vec<Tile>> {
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
                Mirror::published().await.unwrap_or_else(|error| {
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
            include_directory_kinds: true,
            sort: &f.sort,
            limit: f.limit(),
            offset: f.offset,
            ..Default::default()
        };
        return query_tiles(query, mirror.as_ref()).await;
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
    let ids = search::editions(page.data.iter().filter_map(search::Row::edition));
    let mut details = std::collections::HashMap::new();
    if !ids.is_empty() {
        let response = db
            .query(
                &format!(
                    "SELECT entity_id,language,body FROM heya_catalog
            WHERE deleted=0 AND (entity_id,language) IN ({ids}) FORMAT JSONCompactEachRow"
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
        let display = match row.id {
            // A record can retire between the summary and detail queries.
            Some(id) => match details.remove(&(id, row.language)) {
                Some(display) => display,
                None => continue,
            },
            None => Display {
                detail: None,
                overview: None,
                genres: None,
                ratings: None,
                artwork: Vec::new(),
            },
        };
        tiles.push(Tile {
            id,
            mbid: row.musicbrainz,
            kind: row.kind,
            title: row.title,
            year: row.date.get(..4).map(str::to_owned),
            sort_date: (!row.sort_date.is_empty()).then_some(row.sort_date),
            detail: display.detail.map(Json),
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

pub(super) async fn artwork(
    db: &ClickHouse,
    ids: &[(Uuid, String)],
) -> Result<std::collections::HashMap<Uuid, Vec<Image>>> {
    let mut art = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(art);
    }
    let keys = search::editions(ids.iter().map(|(id, lang)| (*id, lang.as_str())));
    let response = db
        .query(
            &format!(
                "SELECT entity_id,JSONExtractRaw(body,'artwork') FROM heya_catalog
         WHERE deleted=0 AND (entity_id,language) IN ({keys}) FORMAT JSONCompactEachRow"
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
    let mut snapshot = crate::archive::catalog::family_scope(pool, id).await?;
    sqlx::query_as(FAMILY)
        .bind(id)
        .fetch_all(&mut *snapshot)
        .await
}
