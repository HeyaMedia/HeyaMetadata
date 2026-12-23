//! Search as you type over saved names. Reads only.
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
    let results = found(&pool, &query).await?;
    Ok(Json(Suggestions { query, results }))
}

/// The kinds that a suggestion can be.
const KINDS: [&str; 5] = ["movie", "tv", "anime", "artist", "person"];

/// Exact names first, then the best known.
async fn found(pool: &PgPool, query: &str) -> Result<Vec<Suggestion>, ApiError> {
    let ids: Vec<i32> = data::found(pool, query, &KINDS, LIMIT)
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .flatten()
        .collect();
    let mut tiles = data::load(pool, &ids, 0)
        .await
        .map_err(ApiError::unavailable)?;
    let name = catalog::lookup::name_key(query);
    tiles.sort_by(|a, b| {
        let exact = |t: &data::Tile| catalog::lookup::name_key(&t.title) == name;
        exact(b)
            .cmp(&exact(a))
            .then_with(|| b.popularity().total_cmp(&a.popularity()))
    });
    Ok(tiles
        .into_iter()
        .take(LIMIT as usize)
        .map(|t| Suggestion {
            href: t.href(),
            context: t.summary(),
            image: cover(&t.art),
            shape: shape(&t.kind),
            kind: label(&t.kind),
            year: t.year,
            title: t.title,
        })
        .collect())
}
