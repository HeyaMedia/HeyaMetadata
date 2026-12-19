//! Regional watch links and hero trailers are read-only catalogue operations.
use super::*;
use crate::{
    catalog::{
        model::{Broadcast, WatchProvider, WatchRegion},
        watch,
    },
    movies::video,
};
use sqlx::types::Json;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Offer {
    pub name: String,
    pub kind: &'static str,
    pub url: String,
    pub logo: Option<String>,
}

pub(super) fn schedule(out: &mut String, b: &Broadcast) {
    let mut when = b.days.join(", ");
    if let Some(time) = &b.time {
        if !when.is_empty() {
            when.push_str(" · ");
        }
        when.push_str(time);
    }
    let next = b.next.as_ref().and_then(|episode| {
        let date = episode.date.as_deref()?;
        Some(match (episode.season, episode.number) {
            (Some(s), Some(n)) => format!("S{s:02} E{n:02} · {date}"),
            _ => date.to_owned(),
        })
    });
    let label = if when.is_empty() && next.is_none() {
        "Broadcast source"
    } else {
        "Original schedule"
    };
    write!(out, r#"<div class="wide broadcast"><dt>{label}</dt><dd>"#).unwrap();
    if !when.is_empty() {
        write!(out, "<span>{}</span>", esc(&when)).unwrap();
        if b.time.is_some()
            && let Some(zone) = &b.timezone
        {
            let city = zone.rsplit('/').next().unwrap_or(zone).replace('_', " ");
            write!(
                out,
                r#"<small title="{}">{} time</small>"#,
                esc(zone),
                esc(&city)
            )
            .unwrap();
        }
    }
    if let Some(next) = next {
        write!(out, "<span>Next · {}</span>", esc(&next)).unwrap();
    }
    write!(out, r#"<small><a href="{}" target="_blank" rel="noopener noreferrer">TVmaze</a> · <a href="https://creativecommons.org/licenses/by-sa/4.0/" target="_blank" rel="noopener noreferrer">CC BY-SA 4.0</a></small></dd></div>"#,esc(&b.source_url)).unwrap();
}

async fn subjects(pool: &PgPool, id: Uuid) -> Result<crate::catalog::Tx<'static>, ApiError> {
    if !crate::archive::catalog_enabled() {
        return pool.begin().await.map_err(ApiError::unavailable);
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(concat!(
        include_str!("availability.sql"),
        " SELECT id FROM subjects"
    ))
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    crate::archive::catalog::scope(pool, &ids)
        .await
        .map_err(ApiError::unavailable)
}

pub(super) async fn watch(pool: &PgPool, id: Uuid, region: &str) -> Result<Vec<Offer>, ApiError> {
    let code = region.to_ascii_uppercase();
    if !watch::valid_region(&code) {
        return Ok(vec![]);
    }
    // Send only the selected market and the shared directory to the renderer.
    type Market = (
        Option<Json<WatchRegion>>,
        Json<BTreeMap<String, WatchProvider>>,
    );
    let mut tx = subjects(pool, id).await?;
    let data: Vec<Market> = sqlx::query_as(concat!(
        include_str!("availability.sql"),
        "
            SELECT DISTINCT ON (priority) p.body#>ARRAY['watch','regions',$2], p.body#>'{watch,providers}'
            FROM subjects s JOIN projection p ON p.entity_id=s.id
            WHERE p.body ? 'watch'
            ORDER BY priority,(p.language='en-US') DESC,p.language"
    ))
    .bind(id)
    .bind(&code)
    .fetch_all(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    // A season with no offers in this market is authoritative. A show-wide
    // subscription must not silently fill that gap.
    let Some((Some(Json(region)), Json(providers))) = data.first() else {
        return Ok(vec![]);
    };
    let mut seen = BTreeSet::new();
    let mut offers = Vec::new();
    for kind in watch::KINDS {
        for provider in region.offers.get(kind).into_iter().flatten() {
            if let Some(p) = providers.get(provider)
                && seen.insert(provider)
            {
                let direct = if matches!(kind, "stream" | "free" | "ads") {
                    // A title homepage opens the series, never a guessed episode.
                    data.iter()
                        .find_map(|(_, directory)| directory.get(provider)?.title_url.as_ref())
                } else {
                    None
                };
                offers.push(Offer {
                    name: p.name.clone(),
                    kind,
                    url: direct.unwrap_or(&region.url).clone(),
                    logo: p.logo_path.as_deref().and_then(|path| tmdb(path, "w92")),
                });
            }
        }
    }
    Ok(offers)
}

/// An episode or season trailer takes precedence over a show-wide one.
/// Ignore teasers, recaps, clips, openings and unvalidated video IDs.
pub(super) async fn trailer(pool: &PgPool, id: Uuid) -> Result<Option<(String, String)>, ApiError> {
    let mut tx = subjects(pool, id).await?;
    let found: Option<(String, String)> = sqlx::query_as(concat!(
        include_str!("availability.sql"),
        "
        SELECT l#>>'{target,value}', l->>'title' FROM subjects s JOIN projection p ON p.entity_id=s.id
        CROSS JOIN LATERAL jsonb_array_elements(p.links) WITH ORDINALITY AS a(l,pos)
        WHERE l->>'relation'='video' AND lower(l->>'role')='trailer'
          AND l#>>'{target,kind}'='video' AND l#>>'{target,scheme}'='youtube'
          AND l#>>'{target,value}' ~ '^[A-Za-z0-9_-]{11}$'
        ORDER BY priority,(language='en-US') DESC,(lower(l->>'title') LIKE '%official%') DESC,language,pos LIMIT 1"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(found.filter(|(id, _)| video::valid_id(id)))
}
