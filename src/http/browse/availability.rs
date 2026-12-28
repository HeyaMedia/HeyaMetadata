//! Regional watch links and hero trailers are read-only catalogue operations.
use super::*;
use crate::{
    catalog::{model::Broadcast, watch},
    movies::video,
};
use sqlx::AssertSqlSafe;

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

/// The record and what its offers and trailers may come from: its own season,
/// then its series. The nearest is first.
const SUBJECTS: &str = "
WITH own AS (SELECT id FROM items WHERE uuid=$1),
  season AS (SELECT e.season_id AS id FROM own JOIN episodes e ON e.item_id=own.id),
  series AS (SELECT s.show_id AS id FROM seasons s
    WHERE s.item_id IN (SELECT id FROM season UNION ALL SELECT id FROM own)),
  subjects AS (
    SELECT id,0 AS priority FROM own
    UNION ALL SELECT id,1 FROM season
    UNION ALL SELECT id,2 FROM series)
";

pub(super) async fn watch(pool: &PgPool, id: Uuid, region: &str) -> Result<Vec<Offer>, ApiError> {
    let code = region.to_ascii_uppercase();
    if !watch::valid_region(&code) {
        return Ok(vec![]);
    }
    // A season with no offers in this market is authoritative. A show-wide
    // subscription must not silently fill that gap.
    let rows: Vec<(String, String, Option<String>, Option<String>)> =
        sqlx::query_as(AssertSqlSafe(format!(
            "{SUBJECTS}, nearest AS (
               SELECT id FROM subjects s
               WHERE EXISTS(SELECT FROM watch_offers o WHERE o.item_id=s.id)
               ORDER BY priority LIMIT 1)
             SELECT c.title,o.type,o.url,a.url
             FROM nearest n JOIN watch_offers o ON o.item_id=n.id
             JOIN terms country ON country.id=o.country_id AND country.code=$2
             JOIN items c ON c.id=o.company_id
             LEFT JOIN artwork a ON a.id=c.image_id
             ORDER BY o.position,c.title"
        )))
        .bind(id)
        .bind(&code)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?;
    let mut offers = Vec::new();
    for kind in watch::KINDS {
        for (name, how, url, logo) in &rows {
            let how = if how == "subscription" { "stream" } else { how };
            if how == kind
                && let Some(url) = url
                && !offers.iter().any(|o: &Offer| &o.name == name)
            {
                offers.push(Offer {
                    name: name.clone(),
                    kind,
                    url: url.clone(),
                    logo: logo
                        .as_deref()
                        .and_then(|path| tmdb(path, "w92").or_else(|| preview(path))),
                });
            }
        }
    }
    Ok(offers)
}

/// The countries with a known offer.
pub(super) async fn markets(pool: &PgPool, id: Uuid) -> Result<Vec<String>, ApiError> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "{SUBJECTS}, nearest AS (
           SELECT id FROM subjects s
           WHERE EXISTS(SELECT FROM watch_offers o WHERE o.item_id=s.id)
           ORDER BY priority LIMIT 1)
         SELECT DISTINCT country.code FROM nearest n
         JOIN watch_offers o ON o.item_id=n.id
         JOIN terms country ON country.id=o.country_id
         WHERE country.code IS NOT NULL ORDER BY 1"
    )))
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

/// An episode or season trailer takes precedence over a show-wide one.
/// Ignore teasers, recaps, clips, openings and unvalidated video IDs.
pub(super) async fn trailer(pool: &PgPool, id: Uuid) -> Result<Option<(String, String)>, ApiError> {
    let found: Option<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "{SUBJECTS}
         SELECT v.key,v.title FROM subjects s JOIN videos v ON v.item_id=s.id
         WHERE v.site='youtube' AND lower(v.type)='trailer' AND v.key ~ '^[A-Za-z0-9_-]{{11}}$'
         ORDER BY priority,(lower(v.title) LIKE '%official%') DESC NULLS LAST,v.position LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(found
        .filter(|(id, _)| video::valid_id(id))
        .map(|(id, title)| (id, title.unwrap_or_else(|| "Trailer".into()))))
}
