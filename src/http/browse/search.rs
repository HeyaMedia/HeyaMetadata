//! Search as you type over saved names and IDs. Reads only.
use super::*;
use axum::Json;
use serde::Serialize;

const LIMIT: i64 = 8;

#[derive(Deserialize)]
pub(super) struct Ask {
    #[serde(default)]
    q: String,
}

#[derive(Serialize)]
pub(super) struct Suggestions {
    query: String,
    results: Vec<Suggestion>,
}

#[derive(Serialize)]
struct Suggestion {
    href: String,
    title: String,
    kind: &'static str,
    year: Option<String>,
    context: Option<String>,
    image: Option<String>,
    shape: &'static str,
}

#[derive(sqlx::FromRow)]
struct Hit {
    id: Uuid,
    kind: String,
    score: f64,
    title: Option<String>,
    year: Option<String>,
    context: Option<String>,
    art: sqlx::types::Json<Vec<Image>>,
}

pub(super) async fn suggest(
    State(pool): State<PgPool>,
    Query(ask): Query<Ask>,
) -> Result<Json<Suggestions>, ApiError> {
    let query = ask.q.trim().to_owned();
    if query.len() > 256 || query.contains('\0') {
        return Err(invalid());
    }
    if query.chars().count() < 2 {
        return Ok(Json(Suggestions {
            query,
            results: Vec::new(),
        }));
    }
    let mut results = if crate::archive::catalog_enabled() {
        published(&pool, &query).await?
    } else {
        saved(&pool, &query).await?
    };
    // Studios and networks follow the records.
    for company in companies::find(&pool, &query, 3).await? {
        results.push(Suggestion {
            href: company.href(),
            image: company.image(),
            kind: company.label(),
            context: Some(plural(company.titles, "title")),
            title: company.name,
            year: None,
            shape: "logo",
        });
    }
    Ok(Json(Suggestions { query, results }))
}

async fn published(pool: &PgPool, query: &str) -> Result<Vec<Suggestion>, ApiError> {
    let f = Filters {
        q: query.into(),
        limit: LIMIT,
        sort: Filters::default_sort("").into(),
        ..Default::default()
    };
    let tiles = data::tiles(pool, &f).await.map_err(ApiError::unavailable)?;
    Ok(tiles
        .into_iter()
        .map(|t| Suggestion {
            href: t.href(),
            title: t.title,
            kind: label(&t.kind),
            year: t.year,
            context: t.detail.as_deref().and_then(summary),
            image: cover(&t.art),
            shape: shape(&t.kind),
        })
        .collect())
}

async fn saved(pool: &PgPool, query: &str) -> Result<Vec<Suggestion>, ApiError> {
    let low = query.to_lowercase();
    let escaped = low
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let mut tx = pool.begin().await.map_err(ApiError::unavailable)?;
    // Allow one or two mistyped letters in a word.
    sqlx::query("SET LOCAL pg_trgm.word_similarity_threshold = 0.45")
        .execute(&mut *tx)
        .await
        .map_err(ApiError::unavailable)?;
    let hits: Vec<Hit> = sqlx::query_as(include_str!("search.sql"))
        .bind(&low)
        .bind(format!("%{escaped}%"))
        .bind(catalog::lookup::name_key(query))
        .bind(format!("{escaped}%"))
        .bind(LIMIT)
        .fetch_all(&mut *tx)
        .await
        .map_err(ApiError::unavailable)?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    // With an exact or prefix match on top, drop hits that only resemble the query.
    let floor = if hits.first().is_some_and(|h| h.score >= 2.0) {
        1.0
    } else {
        0.0
    };
    let artist_ids: Vec<_> = hits
        .iter()
        .filter(|h| h.kind == "artist")
        .map(|h| h.id)
        .collect();
    let mut mbids = std::collections::HashMap::new();
    if !artist_ids.is_empty() {
        let claims: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT entity_id,value FROM claim WHERE kind='artist' AND scheme='musicbrainz'
               AND entity_id=ANY($1) ORDER BY value",
        )
        .bind(&artist_ids)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?;
        for (id, value) in claims {
            if let Ok(mbid) = Uuid::parse_str(&value) {
                mbids.entry(id).or_insert(mbid);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    Ok(hits
        .into_iter()
        .filter(|h| h.score >= floor)
        // Editions of one album often share a title. Show it once.
        .filter(|h| {
            h.kind == "artist" || seen.insert((h.title.clone(), h.kind.clone(), h.context.clone()))
        })
        .filter_map(|h| {
            Some(Suggestion {
                href: format!("/catalog/{}", mbids.get(&h.id).copied().unwrap_or(h.id)),
                title: h.title?,
                kind: label(&h.kind),
                year: h.year.filter(|y| !y.is_empty()),
                context: h.context,
                image: cover(&h.art),
                shape: shape(&h.kind),
            })
        })
        .collect())
}
