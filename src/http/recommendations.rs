//! Ranked local recommendations. A library request never queues a fetch.
use super::{
    ApiError,
    browse::graph,
    shared::{self, Actor},
};
use crate::catalog::model::{Link, RecommendationSource, Reference};
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use heya_metadata_api::{ArtistMemberships, ArtistVideos};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json as DbJson};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/catalog/{id}/similar",get_with(similar,|op|shared::authenticated("Catalog",op)
            .id("catalogSimilar").summary("Read similar and recommended titles")
            .description("Outgoing suggestions on one published record. Each match includes source, relation, rank and native score where available. A missing ID means only a provider reference is known. A known ID may still lack published metadata.")
            .response::<200,Json<Recommendations>>()))
        .api_route("/v1/recommendations",post_with(recommend,|op|shared::authenticated("Catalog",op)
            .id("libraryRecommendations").summary("Recommend additions to a library")
            .description("Send 1–50 published Heya UUIDs. Seeds and up to 1000 exclusions are removed. Sort by distinct seed count, provider count, then reciprocal rank. Scores from different providers are never added. The library is not stored. No upstream calls.")
            .response::<200,Json<Recommendations>>()))
        .api_route("/v1/artists/{id}/memberships",get_with(memberships,|op|shared::authenticated("Music",op)
            .id("artistMemberships").summary("Read band members and groups")
            .description("MusicBrainz memberships with instruments and periods. Discogs members fill in for a group that MusicBrainz lists none for. Reads saved data and the local mirror only.")
            .response::<200,Json<ArtistMemberships>>()))
        .api_route("/v1/artists/{id}/videos",get_with(videos,|op|shared::authenticated("Music",op)
            .id("artistVideos").summary("Read an artist's official videos")
            .description("MusicBrainz video recordings with a YouTube link. Reads saved data and the local mirror only.")
            .response::<200,Json<ArtistVideos>>()))
        .api_route("/v1/artists/{id}/connections",get_with(connections,|op|shared::authenticated("Music",op)
            .id("artistConnections").summary("Explore artist relationships and shared credits")
            .description("Membership, collaborators, other artist relationships and similar artists. Up to 15 per class. Totals describe the bounded local graph. Equal names alone never establish an identity.")
            .response::<200,Json<graph::Graph>>()))
}

#[derive(Deserialize, JsonSchema)]
struct RecommendationIdentity {
    id: Uuid,
}
#[derive(Deserialize, JsonSchema)]
struct SimilarQuery {
    limit: Option<usize>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LibrarySeeds {
    /// 1–50 published catalogue UUIDs.
    seeds: Vec<Uuid>,
    /// Up to 1000 additional catalogue UUIDs to omit.
    #[serde(default)]
    exclude: Vec<Uuid>,
    /// movie, tv, anime, artist, recording, release or release_group.
    #[serde(default)]
    kinds: Vec<String>,
    /// 1–100 results, default 25.
    limit: Option<usize>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
pub(super) struct Recommendations {
    items: Vec<Suggestion>,
    total: usize,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct Suggestion {
    id: Option<Uuid>,
    saved: bool,
    kind: String,
    title: String,
    image: Option<String>,
    target: Reference,
    seed_count: usize,
    provider_count: usize,
    because: Vec<Reason>,
    #[serde(skip)]
    weight: u64,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct Reason {
    seed: Uuid,
    provider: String,
    relation: String,
    direction: String,
    rank: u32,
    /// Source-specific value, e.g. Last.fm match or AniList user votes.
    score: Option<f64>,
    target: Reference,
}
fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_cached")
}
fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")
}

async fn memberships(
    _: Actor,
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
) -> Result<Json<ArtistMemberships>, ApiError> {
    let id = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    graph::members::read(&pool, id)
        .await?
        .map(Json)
        .ok_or_else(missing)
}

async fn videos(
    _: Actor,
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
) -> Result<Json<ArtistVideos>, ApiError> {
    let id = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    graph::videos::read(&pool, id)
        .await?
        .map(Json)
        .ok_or_else(missing)
}

async fn connections(
    _: Actor,
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
) -> Result<Json<graph::Graph>, ApiError> {
    let id = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    graph::build(&pool, id).await?.map(Json).ok_or_else(missing)
}
async fn similar(
    _: Actor,
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
    Query(q): Query<SimilarQuery>,
) -> Result<Json<Recommendations>, ApiError> {
    rank(
        &pool,
        LibrarySeeds {
            seeds: vec![p.id],
            exclude: vec![],
            kinds: vec![],
            limit: q.limit,
        },
    )
    .await
}
async fn recommend(
    _: Actor,
    State(pool): State<PgPool>,
    Json(input): Json<LibrarySeeds>,
) -> Result<Json<Recommendations>, ApiError> {
    rank(&pool, input).await
}

#[derive(sqlx::FromRow)]
struct Seed {
    id: Uuid,
    links: DbJson<Vec<Link>>,
}

async fn rank(pool: &PgPool, input: LibrarySeeds) -> Result<Json<Recommendations>, ApiError> {
    let limit = input.limit.unwrap_or(25);
    if !(1..=50).contains(&input.seeds.len())
        || input.exclude.len() > 1000
        || !(1..=100).contains(&limit)
        || input.kinds.iter().any(|k| {
            !matches!(
                k.as_str(),
                "movie" | "tv" | "anime" | "artist" | "release" | "release_group" | "recording"
            )
        })
    {
        return Err(invalid());
    }
    let seeds: BTreeSet<_> = input.seeds.into_iter().collect();
    let ids = seeds.iter().copied().collect::<Vec<_>>();
    let mut tx = crate::archive::catalog::scope(pool, &ids)
        .await
        .map_err(ApiError::unavailable)?;
    let mut rows: Vec<Seed>=sqlx::query_as(
        "WITH chosen AS (SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,p.links
           FROM projection p JOIN entity e ON p.entity_id=e.id AND NOT e.retired WHERE p.entity_id=ANY($1)
           ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language)
         SELECT id,coalesce((SELECT jsonb_agg(x) FROM
           (SELECT l AS x FROM jsonb_array_elements(links) l WHERE l->>'relation' IN ('similar','recommendation') LIMIT 500) a),'[]') AS links
         FROM chosen ORDER BY id")
        .bind(&ids).fetch_all(&mut *tx).await.map_err(ApiError::unavailable)?;
    drop(tx);
    if rows.len() != seeds.len() {
        return Err(missing());
    }
    // Anime providers identify individual cours. Only an unambiguous exact
    // mapping may turn a recommended entry into a Heya series.
    if rows.iter().any(|row| {
        row.links.iter().any(|link| {
            link.target.as_ref().is_some_and(|t| {
                t.kind == "anime" && matches!(t.scheme.as_str(), "anilist" | "mal")
            })
        })
    }) {
        let mappings:Vec<(String,String,Uuid)>=sqlx::query_as(
            "SELECT k.scheme,k.value,(array_agg(DISTINCT s.entity_id))[1]
             FROM imported_source s JOIN entity e ON e.id=s.entity_id AND NOT e.retired AND e.kind='anime'
             CROSS JOIN LATERAL jsonb_array_elements(s.facts->'links') l
             CROSS JOIN LATERAL jsonb_each_text(l->'external_ids') k(scheme,value)
             WHERE s.provider='anime_lists' AND l->>'relation'='cour' AND k.scheme IN ('anilist','mal')
             AND coalesce(l->>'role','TV') IN ('TV','ONA')
             AND l->'placements'->0->'season' > '0'::jsonb
             GROUP BY k.scheme,k.value HAVING count(DISTINCT s.entity_id)=1")
             .fetch_all(pool).await.map_err(ApiError::unavailable)?;
        let known: BTreeMap<_, _> = mappings
            .iter()
            .map(|(scheme, value, id)| ((scheme, value), *id))
            .collect();
        for row in &mut rows {
            for link in &mut row.links.0 {
                if let Some(t) = &link.target
                    && t.kind == "anime"
                    && link.entity_id.is_none()
                {
                    link.entity_id = known.get(&(&t.scheme, &t.value)).copied();
                }
            }
        }
    }
    let mut excluded = seeds;
    excluded.extend(input.exclude);
    let mut items = BTreeMap::new();
    let targets: Vec<_> = rows
        .iter()
        .flat_map(|r| r.links.iter().filter_map(|l| l.entity_id))
        .collect();
    let known: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id,EXISTS(SELECT FROM projection WHERE entity_id=e.id)
        FROM entity e WHERE id=ANY($1) AND NOT retired",
    )
    .bind(targets)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let saved: BTreeMap<_, _> = known.into_iter().collect();
    for row in rows {
        let mut positions = BTreeMap::new();
        for link in row.links.0 {
            let (Some(provider), Some(target)) = (link.source, link.target) else {
                continue;
            };
            let fallback = positions
                .entry((provider.clone(), link.relation.clone()))
                .or_insert(0_u32);
            *fallback += 1;
            let position = link
                .position
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .unwrap_or(*fallback);
            if link
                .entity_id
                .is_some_and(|id| excluded.contains(&id) || !saved.contains_key(&id))
                || (!input.kinds.is_empty() && !input.kinds.contains(&target.kind))
            {
                continue;
            }
            // Keep unknown references apart unless the full typed provider key agrees.
            let key = (
                link.entity_id,
                link.entity_id.is_none().then(|| target.clone()),
            );
            let item = items.entry(key).or_insert_with(|| Suggestion {
                id: link.entity_id,
                saved: link.entity_id.is_some_and(|id| saved[&id]),
                kind: target.kind.clone(),
                title: link.title,
                image: link.image,
                target: target.clone(),
                seed_count: 0,
                provider_count: 0,
                because: vec![],
                weight: 0,
            });
            let mut sources = link.recommendation_sources;
            if sources.is_empty() {
                sources.push(RecommendationSource {
                    provider,
                    target,
                    rank: position,
                    score: link.score,
                });
            }
            for source in sources {
                let evidence = Reason {
                    seed: row.id,
                    provider: source.provider,
                    relation: link.relation.clone(),
                    direction: "outgoing".into(),
                    rank: source.rank,
                    score: source.score,
                    target: source.target,
                };
                if let Some(previous) = item.because.iter_mut().find(|r| {
                    r.seed == row.id
                        && r.provider == evidence.provider
                        && r.relation == evidence.relation
                }) {
                    if (evidence.rank < previous.rank)
                        || (evidence.rank == previous.rank && evidence.score > previous.score)
                    {
                        *previous = evidence;
                    }
                } else {
                    item.because.push(evidence)
                }
            }
        }
    }
    let mut items: Vec<_> = items.into_values().collect();
    for item in &mut items {
        item.seed_count = item
            .because
            .iter()
            .map(|r| r.seed)
            .collect::<BTreeSet<_>>()
            .len();
        item.provider_count = item
            .because
            .iter()
            .map(|r| &r.provider)
            .collect::<BTreeSet<_>>()
            .len();
        let mut best = BTreeMap::new();
        for r in &item.because {
            let rank = best.entry((r.seed, &r.provider)).or_insert(r.rank);
            *rank = (*rank).min(r.rank);
        }
        item.weight = best.values().map(|&r| 1_000_000 / u64::from(r)).sum();
    }
    items.sort_by_key(|s| std::cmp::Reverse((s.seed_count, s.provider_count, s.weight)));
    let total = items.len();
    items.truncate(limit);
    Ok(Json(Recommendations { items, total }))
}
