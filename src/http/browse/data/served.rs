//! The display of tiles, in two statements a page.
use super::Tile;
use crate::{
    catalog::{
        model::{Image, Rating},
        search,
        served::{self, read},
    },
    musicbrainz::ArtistPreview,
};
use anyhow::{Context, Result};
use sqlx::types::Json;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Display {
    entity_id: Uuid,
    language: String,
    summary: Option<String>,
    popularity: Option<f64>,
    overview: Option<String>,
    genres: Vec<String>,
    rating_source: Option<String>,
    rating_system: Option<String>,
    rating_value: Option<f64>,
    rating_scale: Option<f64>,
}

/// The images of each record.
pub(super) async fn art(ids: &[Uuid]) -> Result<HashMap<Uuid, Vec<Image>>> {
    read::art(ids).await
}

pub(super) async fn tiles(page: search::Page<search::Row>) -> Result<Vec<Tile>> {
    let ids: Vec<Uuid> = page
        .data
        .iter()
        .filter_map(|row| Some(row.edition()?.0))
        .collect();
    let display = async {
        let rows: Vec<Display> = sqlx::query_as(
            "SELECT p.entity_id,p.language,p.summary,p.popularity,d.body AS overview,
                 ARRAY(SELECT coalesce((SELECT g.name FROM genre_name n JOIN genre g ON g.id=n.genre
                           WHERE lower(n.name)=k.key LIMIT 1),k.key)
                       FROM unnest(p.genre_keys) WITH ORDINALITY k(key,n) ORDER BY k.n) AS genres,
                 p.rating_source,p.rating_system,p.rating_value,p.rating_scale
             FROM projection p
             LEFT JOIN description d ON d.source=p.overview_source AND d.language=p.overview_language
             WHERE p.entity_id=ANY($1) AND p.visible",
        )
        .bind(&ids)
        .fetch_all(served::pool()?)
        .await?;
        anyhow::Ok(rows)
    };
    let (rows, mut images) = tokio::try_join!(display, art(&ids))?;
    let mut details: HashMap<(Uuid, String), Display> = rows
        .into_iter()
        .map(|r| ((r.entity_id, r.language.clone()), r))
        .collect();
    let mut tiles = Vec::new();
    for row in page.data {
        let id = row
            .id
            .or(row.musicbrainz)
            .context("missing catalog tile identifier")?;
        let display = match row.edition() {
            // A record can retire between the two queries.
            Some(_) => match details.remove(&(id, row.language.clone())) {
                Some(display) => Some(display),
                None => continue,
            },
            None => None,
        };
        let art = match &display {
            Some(_) => images.remove(&id).unwrap_or_default(),
            None if row.photo.is_empty() => Vec::new(),
            None => vec![crate::catalog::screen::image(
                "tmdb",
                if row.kind == "person" {
                    "profile"
                } else {
                    "poster"
                },
                row.photo,
                &serde_json::Value::Null,
            )],
        };
        let (mut summary, mut popularity, mut overview, mut genres, mut ratings) =
            Default::default();
        if let Some(d) = display {
            summary = d.summary;
            popularity = d.popularity;
            overview = d.overview;
            genres = Some(Json(d.genres));
            ratings = d.rating_value.zip(d.rating_scale).map(|(value, scale)| {
                Json(vec![Rating {
                    source: d.rating_source.unwrap_or_default(),
                    system: d.rating_system.unwrap_or_default(),
                    value,
                    scale,
                    votes: None,
                }])
            });
        }
        tiles.push(Tile {
            id,
            mbid: row.musicbrainz,
            artist_preview: ArtistPreview::default(),
            kind: row.kind,
            title: row.title,
            year: row.date.get(..4).map(str::to_owned),
            sort_date: (!row.sort_date.is_empty()).then_some(row.sort_date),
            detail: None,
            summary,
            popularity,
            overview,
            genres,
            ratings,
            art: Json(art),
            providers: row.providers,
            total: page.total,
        });
    }
    Ok(tiles)
}
