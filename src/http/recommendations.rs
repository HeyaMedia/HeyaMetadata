//! Ranked local recommendations. A library request never queues a fetch.
use super::{ApiError, browse::graph, shared};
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
use heya_metadata_api::{ArtistGuests, ArtistMemberships, ArtistVideos, MoveProof};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/catalog/{id}/similar",get_with(similar,|op|shared::open("Catalog",op)
            .id("catalogSimilar").summary("Read similar and recommended titles")
            .description("Outgoing suggestions on one published record. Each match includes source, relation, rank and native score where available. A missing ID means only a provider reference is known. A known ID may still lack published metadata.")
            .response::<200,Json<Recommendations>>()))
        .api_route("/v1/recommendations",post_with(recommend,|op|shared::open("Catalog",op)
            .id("libraryRecommendations").summary("Recommend additions to a library")
            .description("Send 1–50 published Heya UUIDs. Seeds and up to 1000 exclusions are removed. Sort by distinct seed count, provider count, then reciprocal rank. Scores from different providers are never added. The library is not stored. No upstream calls.")
            .response::<200,Json<Recommendations>>()))
        .api_route("/v1/artists/{id}/memberships",get_with(memberships,|op|shared::open("Music",op)
            .id("artistMemberships").summary("Read band members and groups")
            .description("MusicBrainz memberships with instruments and periods. Discogs members fill in for a group that MusicBrainz lists none for. Reads saved data and the local mirror only.")
            .response::<200,Json<ArtistMemberships>>()))
        .api_route("/v1/artists/{id}/move-proof",get_with(move_proof,|op|shared::open("Music",op)
            .id("artistMoveProof").summary("Judge whether an album record is this artist's")
            .description("For a media server that would move an album between artists of one name. Says whether MusicBrainz credits the record to the artist, and whether releases that MusicBrainz credits prove or dispute the artist's shop pages. Releases made from a shop do not count. Reads saved data only.")
            .response::<200,Json<MoveProof>>()))
        .api_route("/v1/artists/{id}/guests",get_with(guests,|op|shared::open("Music",op)
            .id("artistGuests").summary("Find which artist of a name is a guest of this one")
            .description("For a credit such as \"Artist, Guest\" when several artists have the guest's name. Lists those that MusicBrainz credits together with this artist on a recording or a release. Exactly one is a proof. Reads saved data only.")
            .response::<200,Json<ArtistGuests>>()))
        .api_route("/v1/artists/{id}/music-videos",get_with(video_catalog,|op|shared::open("Music",op)
            .id("artistMusicVideos").summary("List an artist's music videos and review candidates")
            .description("Reads saved metadata. Distinct video recordings keep separate identities. Counts cover every page. Candidates require review.")
            .response::<200,Json<heya_metadata_api::MusicVideoCatalog>>()))
        .api_route("/v1/artists/{id}/videos",get_with(videos,|op|shared::open("Music",op)
            .id("artistVideos").summary("Read an artist's official videos")
            .description("MusicBrainz video recordings with a YouTube link. Reads saved data and the local mirror only.")
            .response::<200,Json<ArtistVideos>>()))
        .api_route("/v1/artists/{id}/connections",get_with(connections,|op|shared::open("Music",op)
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

#[derive(Deserialize, JsonSchema)]
struct MoveQuery {
    /// The album or release record that would move.
    record: Uuid,
}

#[derive(Deserialize, JsonSchema)]
struct GuestQuery {
    /// The guest's name as printed.
    #[schemars(length(min = 1, max = 500))]
    name: String,
}

async fn guests(
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
    Query(query): Query<GuestQuery>,
) -> Result<Json<ArtistGuests>, ApiError> {
    let artist = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    crate::catalog::guests::read(&pool, artist, &query.name)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(missing)
}

async fn move_proof(
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
    Query(query): Query<MoveQuery>,
) -> Result<Json<MoveProof>, ApiError> {
    let artist = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    let record = crate::catalog::access::open_id(&pool, query.record)
        .await
        .map_err(ApiError::unavailable)?;
    crate::catalog::shop_proof::read(&pool, artist, record)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(missing)
}

#[derive(Deserialize, JsonSchema)]
struct VideoPage {
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn video_catalog(
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
    Query(page): Query<VideoPage>,
) -> Result<Json<heya_metadata_api::MusicVideoCatalog>, ApiError> {
    // A library can read thousands of saved lists. Follow merges without
    // spending an enrichment turn or suppressing a later artist detail read.
    let id = crate::catalog::access::resolve_id(&pool, p.id, false)
        .await
        .map_err(ApiError::unavailable)?;
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    graph::videos::catalog(&pool, id, page.offset.unwrap_or_default(), limit)
        .await?
        .map(Json)
        .ok_or_else(missing)
}

async fn videos(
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
    State(pool): State<PgPool>,
    Path(p): Path<RecommendationIdentity>,
) -> Result<Json<graph::Graph>, ApiError> {
    let id = crate::catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    graph::build(&pool, id).await?.map(Json).ok_or_else(missing)
}
async fn similar(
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
    State(pool): State<PgPool>,
    Json(input): Json<LibrarySeeds>,
) -> Result<Json<Recommendations>, ApiError> {
    rank(&pool, input).await
}

struct Seed {
    id: Uuid,
    links: Vec<Link>,
}

/// The suggestions that each published seed links to.
async fn seeds_of(pool: &PgPool, ids: &[Uuid]) -> anyhow::Result<Vec<Seed>> {
    let found: Vec<i32> = crate::items::by_uuid(&mut *pool.acquire().await?, ids)
        .await?
        .into_values()
        .collect();
    let mut rows: Vec<Seed> = crate::catalog::read::records(pool, &found, "en-US")
        .await?
        .into_iter()
        .map(|item| Seed {
            id: item.record.id,
            links: item
                .links
                .into_iter()
                .filter(|l| matches!(l.relation.as_str(), "similar" | "recommendation"))
                .take(500)
                .collect(),
        })
        .collect();
    rows.sort_by_key(|row| row.id);
    Ok(rows)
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
    let mut rows = seeds_of(pool, &ids).await.map_err(ApiError::unavailable)?;
    if rows.len() != seeds.len() {
        return Err(missing());
    }
    // Anime providers identify individual cours. Only an unambiguous exact
    // mapping may turn a recommended entry into a Heya series.
    let (schemes, values): (Vec<String>, Vec<String>) = rows
        .iter()
        .flat_map(|row| &row.links)
        .filter_map(|link| link.target.as_ref())
        .filter(|t| t.kind == "anime" && matches!(t.scheme.as_str(), "anilist" | "mal"))
        .map(|t| (t.scheme.clone(), t.value.clone()))
        .unzip();
    if !schemes.is_empty() {
        let mappings: Vec<(String, String, Uuid)> = sqlx::query_as(
            "SELECT e.provider,e.value,i.uuid FROM unnest($1::text[],$2::text[]) w(provider,value)
             JOIN external_ids e ON e.kind='season' AND e.provider=w.provider AND e.value=w.value
             JOIN seasons s ON s.item_id=e.item_id JOIN items i ON i.id=s.show_id
             UNION
             SELECT e.provider,e.value,i.uuid FROM unnest($1::text[],$2::text[]) w(provider,value)
             JOIN external_ids e ON e.kind='show' AND e.provider=w.provider AND e.value=w.value
             JOIN items i ON i.id=e.item_id",
        )
        .bind(schemes)
        .bind(values)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?;
        let known: BTreeMap<_, _> = mappings
            .iter()
            .map(|(scheme, value, id)| ((scheme, value), *id))
            .collect();
        for row in &mut rows {
            for link in &mut row.links {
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
    let known: Vec<(Uuid, bool)> = sqlx::query_as(concat!(
        "SELECT uuid,EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
        crate::sources::has_answer!("s"),
        ")
                 OR EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
             FROM items i WHERE uuid=ANY($1)"
    ))
    .bind(targets)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let saved: BTreeMap<_, _> = known.into_iter().collect();
    for row in rows {
        let mut positions = BTreeMap::new();
        for link in row.links {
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
