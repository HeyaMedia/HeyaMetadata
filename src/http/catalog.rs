use super::{
    ApiError, Problem,
    shared::{self, Reader},
};
use crate::catalog::{
    self,
    lookup::{self, Decision, Discovery, Hit},
    model::{Edition, Explanation, Link, SourceState},
    sync,
};
use aide::{
    axum::{
        ApiRouter,
        routing::{get_with, post_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use heya_metadata_api::{
    AnimeTitle, BarcodeReleases, CreditPage, CreditRequest, EditionsSearch, FamilyRequest,
    LinkPage, LinkQuery, RecordingMatch, RecordingVersions, ReleaseEditions, Search, Selection,
    SongFamily,
};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/catalog/{id}/recordings",get_with(recordings,|op|{
            shared::open("Music",op).id("recordingMatches").summary("Compare recording versions")
                .description("Compare saved recordings across providers by primary artist, duration and ISRC or title. Confidence measures evidence strength. No identities are merged.")
                .response::<200,Json<Vec<RecordingMatch>>>()
        }))
        .api_route(
            "/v1/anime/titles",
            get_with(anime_titles, |op| {
                shared::open("Anime",op).id("animeTitles").summary("Look up an AniDB title")
                    .description("Search up to 25 exact normalized names and aliases in the local title index. Only verified cour mappings supply series UUIDs.")
                    .response::<200, Json<Vec<AnimeTitle>>>()
            }),
        )
        .api_route(
            "/v1/discoveries",
            post_with(discover, |op| {
                decision(op).id("discover")
                    .summary("Discover a record")
                    .description("Send known provider IDs or search by title. Title-only requests can return candidates or no_match. A 202 receipt tracks a new fetch. Repeat the same discovery after it becomes ready to check all supplied IDs against the saved record.")
            }),
        )
        .api_route(
            "/v1/resolutions",
            post_with(select, |op| {
                decision(op).id("resolveCandidate").summary("Select a candidate")
                    .description("Submit the candidate token from a provider hit within 15 minutes. A local hit has an id you can read directly. If selection returns 202, poll the private receipt, then repeat selection or open the entity_id returned by the receipt.")
            }),
        )
        .api_route(
            "/v1/search",
            get_with(search, |op| {
                open(op).id("search").summary("Search records")
                    .description("Search saved titles, aliases and identifiers. Without an exact title, the first page also asks the providers and waits up to three seconds. X-Heya-Search is complete, running or unavailable. Repeat a running search for its remaining results. Read a hit by its ID to fetch its full record. Open an artist by its catalog ID or MusicBrainz ID. For other hits without a catalog ID, submit the MusicBrainz ID in discovery ids.")
                    .response::<200, Json<Vec<Hit>>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}",
            get_with(detail, |op| {
                open(op).id("catalogDetail").summary("Read a record")
                    .description("Use a Heya ID or the MusicBrainz ID of an imported music record. A detail read schedules missing sections for every configured provider with a verified ID. A linked item can return 202 during its first lookup. Use record.id for subsequent events. English is the default. Choose a locale from available_languages to read saved translations. Title and overview can each fall back independently. Their evidence identifies the source and language. Use record.language with revision for sync and cache ETags separately per requested locale. X-Heya-Freshness reports source freshness even on 304. view=head answers sooner: it has no counts, watch offers, homepage, releases, broadcast, network or season order, and only the first picture of each category. Read the rest without it. A merged record redirects to its current UUID.")
                    .response::<200, Json<Edition>>()
                    .response::<202, Json<shared::PendingDecision>>()
                    .response::<304, ()>()
                    .response::<308, ()>()
                    .response::<409, Json<Problem>>()
                    .response::<410, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/sources",
            get_with(sources, |op| {
                open(op).id("catalogSources").summary("Inspect sources")
                    .description("Explain selected fields and check source availability.")
                    .response::<200, Json<Explanation>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/discography",
            get_with(discography, |op| {
                open(op).id("artistDiscography").summary("Browse a discography")
                    .description("Items are ordered by release date, newest first. Undated releases appear last. Versions retain preference order. Open the first version's entity_id for the default edition.")
                    .response::<200, Json<catalog::discography::Discography>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/links",
            get_with(links, |op| {
                open(op).id("catalogLinks").summary("Browse related records")
                    .description("Filter by relation such as `cast`, `season`, `episode`, `cour`, `track` or `store_track`. Use a link's entity_id for a saved record. If it has no snapshot, send target.kind and the target's scheme and value in discovery ids. order, season and number match a single placement. Follow next as the offset with the same filters and language.")
                    .response::<200, Json<LinkPage>>()
            }),
        )
        .api_route(
            "/v1/catalog/barcode/{code}",
            get_with(barcode_releases, |op| {
                open(op).id("barcodeReleases").summary("Find releases by barcode")
                    .description("The saved MusicBrainz releases with a barcode of 8 to 14 digits, written with or without leading zeros, with their release group and credited names. At most 25. Nothing is queued or fetched.")
                    .response::<200, Json<BarcodeReleases>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/versions",
            get_with(recording_versions, |op| {
                open(op).id("recordingVersions").summary("Find other versions of a recording")
                    .description("Other saved recordings by an artist of this recording whose title is `title` or `also`, with length, disambiguation and the albums that hold them. At most 100. Nothing is queued or fetched.")
                    .response::<200, Json<RecordingVersions>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/editions",
            get_with(editions, |op| {
                open(op).id("albumEditions").summary("Compare album editions")
                    .description("The saved editions of the album behind a release or release group ID, with the songs of each: the release, the releases of its group, and releases of the same artist with the same title. Saved data only, nothing is queued or fetched. songs is how many songs the caller has. At most 60 editions, those with the closest song count first; more says that some were left out. The ETag changes with the answer.")
                    .response::<200, Json<ReleaseEditions>>()
                    .response::<304, ()>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/editions/search",
            post_with(search_editions, |op| {
                decision(op).id("searchAlbumEditions").summary("Search a store for editions")
                    .description("Search Deezer once for the album behind a release or release group ID, with its title and first artist, and read up to three of the albums found. Uses the normal provider queue, and a saved answer is not asked again. Repeat while state is pending. What was found then appears among the editions.")
                    .response::<200, Json<EditionsSearch>>()
            }),
        )
        .api_route(
            "/v1/catalog/{id}/ensure",
            post_with(ensure, |op| {
                decision(op).id("catalogEnsure").summary("Fetch a section")
                    .description("Request one section, such as `detail`, movie `ratings`, series `tvdb` or `numbering`, or artist `discography`. Sections depend on the kind and its verified provider IDs. For a mapped anime cour, use a section such as `anilist:116589` on the series UUID.")
            }),
        )
        .api_route(
            "/v1/catalog/bulk",
            post_with(bulk, |op| {
                open(op).id("catalogBulk").summary("Read a saved hierarchy")
                    .description("Send 1 to 32 canonical IDs and a depth of 0 to 3. Returns full editions and links together. At most 96 records or 4 MiB of item data. Continue deferred IDs in smaller groups. Use individual detail reads for unavailable or oversized IDs. Only roots trigger enrichment.")
                    .response::<200, Json<heya_metadata_api::CatalogBulkPage>>()
            }),
        )
        .api_route(
            "/v1/catalog/names",
            post_with(other_names, |op| {
                open(op).id("catalogNames").summary("Read names in other scripts")
                    .description("Send 1 to 500 canonical IDs of songs, albums and artists. Returns the names of each in another script than its title, such as the English and romaji names of a Japanese song. Unknown IDs and other kinds are left out. Reads saved data only and triggers no enrichment.")
                    .response::<200, Json<Vec<heya_metadata_api::ItemNames>>>()
            }),
        )
        .api_route(
            "/v1/catalog/anime-relations",
            post_with(anime_relations, |op| {
                open(op).id("animeRelations").summary("Read what belongs to anime")
                    .description("Send 1 to 500 canonical IDs. Returns the sequels, prequels, side stories and other related anime of each. IDs without any are left out. Reads saved data only and triggers no enrichment.")
                    .response::<200, Json<Vec<heya_metadata_api::AnimeRelations>>>()
            }),
        )
        .api_route(
            "/v1/catalog/album-series",
            post_with(album_series, |op| {
                open(op).id("albumSeries").summary("Read the series of albums")
                    .description("Send 1 to 500 MusicBrainz IDs of release groups and releases. Returns each series that one of them is part of, with all its albums in order. Lists of albums by others, such as charts and prizes, are left out. Reads the local MusicBrainz copy only.")
                    .response::<200, Json<Vec<heya_metadata_api::AlbumSeries>>>()
            }),
        )
        .api_route(
            "/v1/catalog/genres",
            post_with(genres, |op| {
                open(op).id("catalogGenres").summary("Read genres")
                    .description("Send 1 to 500 canonical IDs. Returns the genres of each, as its record has them. Unknown IDs are left out. Reads saved data only and triggers no enrichment.")
                    .response::<200, Json<Vec<heya_metadata_api::ItemGenres>>>()
            }),
        )
        .api_route(
            "/v1/catalog/explicit",
            post_with(explicit, |op| {
                open(op).id("catalogExplicit").summary("Read which songs are explicit")
                    .description("Send 1 to 500 canonical IDs. Returns those of songs that a shop calls explicit. Reads saved data only and triggers no enrichment.")
                    .response::<200, Json<Vec<Uuid>>>()
            }),
        )
        .api_route(
            "/v1/catalog/credits",
            post_with(credits, |op| {
                open(op).id("musicCredits").summary("Read music credits")
                    .description("Send up to 500 MusicBrainz recording IDs and 16 release IDs. Returns artist relationships of each, and the writers of each performed work, from the local MusicBrainz copy. Returns 503 until that copy is published.")
                    .response::<200, Json<CreditPage>>()
            }),
        )
        .api_route(
            "/v1/catalog/song-families",
            post_with(song_families, |op| {
                open(op).id("songFamilies").summary("Read versions, remixes and samples")
                    .description("Send up to 8 MusicBrainz recording IDs. Returns the recordings of the same works by other artists, and those linked as a remix, a sample or a mashup, from the local MusicBrainz copy. Returns 503 until that copy is published.")
                    .response::<200, Json<BTreeMap<Uuid, SongFamily>>>()
            }),
        )
        .api_route(
            "/v1/batch",
            post_with(batch, |op| {
                open(op).id("catalogBatch").summary("Compare revisions")
                    .description("Compare up to 100 saved revisions in request order. Set each item's language to record.language from the earlier read so a change from fallback to a translation is detected even if their revisions match.")
                    .response::<200, Json<Vec<sync::BatchStatus>>>()
            }),
        )
        .api_route(
            "/v1/changes",
            get_with(changes, |op| {
                open(op).id("catalogChanges").summary("Replay changes")
                    .description("Send stream_id and after=next for subsequent pages. On 409 discard the cursor and reconcile local IDs with batch before replay.")
                    .response::<200, Json<sync::ChangePage>>()
                    .response::<409, Json<Problem>>()
            }),
        )
}

fn open(op: TransformOperation<'_>) -> TransformOperation<'_> {
    shared::open("Catalog", op)
}
fn own(op: TransformOperation<'_>) -> TransformOperation<'_> {
    shared::open("Catalog", op)
}
fn decision(op: TransformOperation<'_>) -> TransformOperation<'_> {
    own(op)
        .response::<200, Json<Decision>>()
        .response::<202, Json<shared::PendingDecision>>()
        .response::<409, Json<Problem>>()
        .response::<429, Json<Problem>>()
}

#[derive(Deserialize, JsonSchema)]
struct Identity {
    id: Uuid,
}
#[derive(Deserialize, JsonSchema, Default)]
struct CatalogLanguage {
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Use und for a saved untagged original.
    language: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
struct RecordOptions {
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Use und for a saved untagged original.
    language: Option<String>,
    /// Leave it out for the whole record. head answers sooner, with what the top of a page shows.
    view: Option<RecordView>,
}
#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RecordView {
    Head,
}
#[derive(Deserialize, JsonSchema)]
struct EnsureOptions {
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    language: Option<String>,
    /// Defaults to detail. Other sections depend on the kind and verified IDs.
    section: Option<String>,
}
impl CatalogLanguage {
    fn lang(&self) -> Result<&'static str, ApiError> {
        lookup::read_locale(self.language.as_deref()).ok_or_else(invalid)
    }
}

/// For an answer that may be another one a minute later.
pub(super) const SOON: &str = "public, max-age=60";

pub(super) fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")
}
fn absent() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_cached")
}

fn reply(d: Decision) -> Result<Response, ApiError> {
    match d.state.as_str() {
        "invalid" => Err(invalid()),
        "not_found" => Err(absent()),
        "failed" => Err(ApiError::new(
            StatusCode::CONFLICT,
            "operator_retry_required",
        )),
        "full" => Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "queue_full")),
        "paused" => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_paused",
        )),
        "pending" => Ok(shared::pending_decision(
            "requests",
            d.request_id.ok_or_else(invalid)?,
        )),
        _ => Ok(Json(d).into_response()),
    }
}

async fn discover(
    State(pool): State<PgPool>,
    Json(d): Json<Discovery>,
) -> Result<Response, ApiError> {
    reply(
        lookup::discover(&pool, crate::movies::Ticket::Receipt, &d)
            .await
            .map_err(ApiError::unavailable)?,
    )
}
#[derive(Deserialize, JsonSchema)]
struct AnimeTitleQuery {
    /// Exact title or alias, up to 256 UTF-8 bytes.
    q: String,
}

async fn anime_titles(
    State(pool): State<PgPool>,
    Query(query): Query<AnimeTitleQuery>,
) -> Result<Json<Vec<AnimeTitle>>, ApiError> {
    if query.q.trim().is_empty() || query.q.len() > 256 || query.q.contains('\0') {
        return Err(invalid());
    }
    catalog::anime::titles::find(&pool, &query.q)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn recordings(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
) -> Result<Json<Vec<RecordingMatch>>, ApiError> {
    catalog::recordings::matches(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(absent)
}

async fn search(
    reader: Reader,
    State(pool): State<PgPool>,
    Query(q): Query<Search>,
) -> Result<Response, ApiError> {
    let (state, hits) = find(&pool, &reader, &q).await?;
    Ok(([("x-heya-search", state)], Json(hits)).into_response())
}

/// The hits of a search, and how far the providers got.
pub(super) async fn find(
    pool: &PgPool,
    reader: &Reader,
    q: &Search,
) -> Result<(&'static str, Vec<Hit>), ApiError> {
    let lang = lookup::read_locale(q.language.as_deref()).ok_or_else(invalid)?;
    let limit = q.limit.unwrap_or(20);
    let offset = q.offset.unwrap_or_default();
    if !(1..=100).contains(&limit)
        || !(0..=10000).contains(&offset)
        || q.q.trim().is_empty()
        || q.q.len() > 256
        || q.q.contains('\0')
        || q.kind.as_deref().is_some_and(|kind| kind.contains('\0'))
    {
        return Err(invalid());
    }
    let kind = q.kind.as_deref();
    let exact = q.exact == Some(true);
    let local = async || {
        lookup::search(pool, &q.q, kind, lang, q.year, limit, offset)
            .await
            .map_err(ApiError::unavailable)
    };
    let mut hits = local().await?;
    let mut state = "complete";
    // A page or a title that we know needs nothing from outside. Judge each
    // kind by itself, because a film can share its name with an artist.
    use catalog::found::{self, Ask, Progress};
    let mut kinds = kind.map_or_else(|| found::GENERAL.to_vec(), |kind| vec![kind]);
    kinds.retain(|kind| !hits.iter().any(|hit| hit.exact && hit.kind == *kind));
    let outside = offset == 0 && !kinds.is_empty() && !exact && q.saved != Some(true);
    if outside && !reader.may_ask("search") {
        state = "unavailable";
    } else if outside {
        let ask = Ask {
            query: &q.q,
            kinds: &kinds,
            year: q.year,
            language: lookup::locale(Some(lang)).unwrap_or("en-US"),
        };
        let progress = found::outside(
            pool,
            crate::movies::Ticket::Receipt,
            &ask,
            Duration::from_secs(3),
        )
        .await
        .map_err(ApiError::unavailable)?;
        state = match progress {
            Progress::Complete => "complete",
            Progress::Running => "running",
            Progress::Unavailable => "unavailable",
        };
        hits = local().await?;
    }
    Ok((state, hits))
}
async fn detail(
    reader: Reader,
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
    Query(opts): Query<RecordOptions>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let lang = lookup::read_locale(opts.language.as_deref()).ok_or_else(invalid)?;
    let top = matches!(opts.view, Some(RecordView::Head));
    let view = if top { "&view=head" } else { "" };
    use catalog::access::Detail;
    if !may_read(&pool, &reader, p.id).await? {
        return Err(absent());
    }
    let found = catalog::access::detail(&pool, crate::movies::Ticket::Receipt, p.id, lang, top)
        .await
        .map_err(ApiError::unavailable)?;
    let item = match found {
        Detail::Saved(item) => *item,
        Detail::Retired(Some(id)) => {
            return Ok((
                StatusCode::PERMANENT_REDIRECT,
                [(
                    header::LOCATION,
                    format!("/v1/catalog/{id}?language={lang}{view}"),
                )],
            )
                .into_response());
        }
        Detail::Retired(None) => return Err(ApiError::new(StatusCode::GONE, "retired")),
        // Nobody holds a receipt for this one. It is there when it is asked for
        // again.
        Detail::Lookup(d) if d.state == "pending" && d.request_id.is_none() => {
            return Err(absent());
        }
        Detail::Lookup(d) => return reply(d),
        Detail::Unknown => return Err(absent()),
    };
    // What only MusicBrainz knows is as fresh as our copy.
    let fresh: bool = sqlx::query_scalar(
        "SELECT coalesce(
            (SELECT bool_and(s.state IN ('ready','missing') AND s.checked_at>now()-interval '24 hours')
             FROM sources s WHERE s.item_id=i.id AND (s.language_id IS NULL OR s.language_id=
                (SELECT id FROM terms WHERE family='language' AND code=$2))),
            EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id))
         FROM items i WHERE i.uuid=$1",
    )
    .bind(item.record.id)
    .bind(&item.record.language)
    .fetch_one(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    // Two requests can share the same source revision while selecting
    // different embedded translations.
    let mut tag = catalog::bulk::tag(&item, lang);
    if top {
        tag.insert_str(tag.len() - 1, "-head");
    }
    shared::conditional(headers, tag, item, fresh)
}
/// Whether a read may go on. That of a record which is only a name so far asks
/// a provider for the rest.
pub(super) async fn may_read(pool: &PgPool, reader: &Reader, id: Uuid) -> Result<bool, ApiError> {
    let found = catalog::access::find(pool, id, false)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(found.is_none_or(|item| item.published) || reader.may_ask("queue"))
}

async fn bulk(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::CatalogBulk>,
) -> Result<Json<heya_metadata_api::CatalogBulkPage>, ApiError> {
    if !(1..=32).contains(&input.ids.len()) || input.ids.iter().any(Uuid::is_nil) || input.depth > 3
    {
        return Err(invalid());
    }
    let lang = lookup::read_locale(input.language.as_deref()).ok_or_else(invalid)?;
    let roots = input.queue_missing.then(|| input.ids.clone());
    let mut page = catalog::bulk::read(&pool, input, lang)
        .await
        .map_err(ApiError::unavailable)?;
    if let Some(roots) = roots {
        lookup::enqueue_missing(&pool, crate::movies::Ticket::Receipt, &roots, &mut page)
            .await
            .map_err(ApiError::unavailable)?;
    }
    Ok(Json(page))
}

async fn album_series(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::SeriesRequest>,
) -> Result<Json<Vec<heya_metadata_api::AlbumSeries>>, ApiError> {
    if input.albums.is_empty() || input.albums.len() > 500 {
        return Err(invalid());
    }
    catalog::album_series::read(&pool, &input.albums)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn other_names(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::NameIds>,
) -> Result<Json<Vec<heya_metadata_api::ItemNames>>, ApiError> {
    if !(1..=500).contains(&input.ids.len()) {
        return Err(invalid());
    }
    catalog::other_names::read(&pool, &input.ids)
        .await
        .map_err(ApiError::unavailable)
        .map(Json)
}

async fn anime_relations(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::GenreIds>,
) -> Result<Json<Vec<heya_metadata_api::AnimeRelations>>, ApiError> {
    if !(1..=500).contains(&input.ids.len()) {
        return Err(invalid());
    }
    catalog::anime_relations::read(&pool, &input.ids)
        .await
        .map_err(ApiError::unavailable)
        .map(Json)
}

async fn genres(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::GenreIds>,
) -> Result<Json<Vec<heya_metadata_api::ItemGenres>>, ApiError> {
    if !(1..=500).contains(&input.ids.len()) {
        return Err(invalid());
    }
    catalog::read::genres(&pool, &input.ids)
        .await
        .map_err(ApiError::unavailable)
        .map(Json)
}

async fn explicit(
    State(pool): State<PgPool>,
    Json(input): Json<heya_metadata_api::GenreIds>,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    if !(1..=500).contains(&input.ids.len()) {
        return Err(invalid());
    }
    catalog::read::explicit(&pool, &input.ids)
        .await
        .map_err(ApiError::unavailable)
        .map(Json)
}

async fn credits(
    State(pool): State<PgPool>,
    Json(input): Json<CreditRequest>,
) -> Result<Json<CreditPage>, ApiError> {
    let count = input.recordings.len() + input.releases.len();
    if count == 0 || input.recordings.len() > 500 || input.releases.len() > 16 {
        return Err(invalid());
    }
    songs(&pool)
        .await?
        .credits(&input.recordings, &input.releases)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

/// The copy of MusicBrainz, once it has songs and works.
async fn songs(pool: &PgPool) -> Result<crate::musicbrainz::Mirror, ApiError> {
    crate::musicbrainz::Mirror::published(pool)
        .await
        .map_err(ApiError::unavailable)?
        .filter(|m| m.has("recording") && m.has("release") && m.has("work"))
        .ok_or_else(|| ApiError::unavailable(anyhow::anyhow!("MusicBrainz is not published")))
}

async fn song_families(
    State(pool): State<PgPool>,
    Json(input): Json<FamilyRequest>,
) -> Result<Json<BTreeMap<Uuid, SongFamily>>, ApiError> {
    if !(1..=8).contains(&input.recordings.len()) {
        return Err(invalid());
    }
    songs(&pool)
        .await?
        .families(&input.recordings)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

/// The saved record of an item with its links.
pub(super) async fn bundle(
    pool: &PgPool,
    item: &lookup::Item,
    lang: &str,
) -> Result<Option<heya_metadata_api::CatalogBundle>, ApiError> {
    let found = catalog::read::recent(pool, item.id, item.revision, lang)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(found.map(|found| {
        let edition = catalog::model::Edition {
            revision: found.revision,
            available_languages: found.languages.clone(),
            record: found.record.clone(),
        };
        heya_metadata_api::CatalogBundle {
            etag: catalog::bulk::tag(&edition, lang),
            edition,
            links: found.links.clone(),
        }
    }))
}

/// The record of a public ID in one language.
async fn stored(
    pool: &PgPool,
    id: Uuid,
    lang: &str,
) -> Result<std::sync::Arc<catalog::read::Stored>, ApiError> {
    let item = catalog::access::find(pool, id, true)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(absent)?;
    catalog::read::recent(pool, item.id, item.revision, lang)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(absent)
}

async fn sources(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
    Query(opts): Query<CatalogLanguage>,
) -> Result<Json<Explanation>, ApiError> {
    let found = stored(&pool, p.id, opts.lang()?).await?;
    let sources: Vec<SourceState> = sqlx::query_as(
        "SELECT s.provider,s.key AS external,coalesce(t.code,'und') AS language,
            CASE s.state WHEN 'waiting' THEN 'queued' ELSE s.state END AS state,
            s.attempts::int AS attempts,s.error AS error_code,
            coalesce(s.checked_at>now()-interval '24 hours',false) AS fresh,
            coalesce((extract(epoch FROM s.changed_at)*1000000)::bigint,0) AS revision,
            1 AS adapter,extract(epoch FROM s.checked_at)::bigint AS checked_at,
            NULL::text AS observed_title,NULL::text AS observed_date,
            coalesce(s.state='waiting' AND s.retry_at>now(),false) AS deferred,
            NULL::bigint AS deadline,encode(a.checksum,'hex') AS digest
         FROM sources s LEFT JOIN terms t ON t.id=s.language_id
         LEFT JOIN answers a ON a.source_id=s.id
         WHERE s.item_id=$1 ORDER BY s.provider,s.section,s.key,t.code",
    )
    .bind(found.item_id)
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(Json(Explanation {
        result: Edition {
            revision: found.revision,
            available_languages: found.languages.clone(),
            record: found.record.clone(),
        },
        sources,
    }))
}
async fn ensure(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
    Query(opts): Query<EnsureOptions>,
) -> Result<Response, ApiError> {
    reply(
        lookup::ensure_section(
            &pool,
            crate::movies::Ticket::Receipt,
            p.id,
            lookup::locale(opts.language.as_deref()).ok_or_else(invalid)?,
            opts.section.as_deref().unwrap_or("detail"),
            false,
        )
        .await
        .map_err(ApiError::unavailable)?,
    )
}

async fn select(
    State(pool): State<PgPool>,
    Json(input): Json<Selection>,
) -> Result<Response, ApiError> {
    reply(
        lookup::select(&pool, crate::movies::Ticket::Receipt, input.candidate)
            .await
            .map_err(ApiError::unavailable)?,
    )
}

/// True if a link has a placement that agrees with every given filter.
/// A release that something only mentioned has no tracks until it is read. A
/// request for its tracks queues that read, at its provider's pace.
async fn read_release(
    pool: &PgPool,
    ticket: crate::movies::Ticket,
    id: Uuid,
) -> anyhow::Result<()> {
    if let Some(item) = lookup::find(pool, id).await?
        && item.kind == "release"
        && !item.published
    {
        lookup::select(pool, ticket, id).await?;
    }
    Ok(())
}

async fn links(
    reader: Reader,
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
    Query(q): Query<LinkQuery>,
) -> Result<Response, ApiError> {
    let lang = lookup::read_locale(q.language.as_deref()).ok_or_else(invalid)?;
    let limit = q.limit.unwrap_or(25);
    let offset = q.offset.unwrap_or_default();
    if !(1..=100).contains(&limit)
        || !(0..=100_000).contains(&offset)
        || [&q.relation, &q.order, &q.number]
            .into_iter()
            .flatten()
            .any(|value| value.contains('\0'))
    {
        return Err(invalid());
    }
    let found = stored(&pool, p.id, lang).await?;
    let mut links: Vec<Link> = found
        .links
        .iter()
        .filter(|l| q.matches(l))
        .skip(offset as usize)
        .take(limit as usize + 1)
        .cloned()
        .collect();
    let next = (links.len() > limit as usize).then_some(offset + limit);
    links.truncate(limit as usize);
    let tracks = matches!(q.relation.as_deref(), Some("track" | "store_track"));
    let unread = tracks && offset == 0 && links.is_empty();
    if unread
        && may_read(&pool, &reader, p.id).await?
        && let Err(error) = read_release(&pool, crate::movies::Ticket::Receipt, p.id).await
    {
        tracing::warn!(id=%p.id, %error, "could not queue the read of a release");
    }
    let page = Json(LinkPage {
        revision: found.revision,
        links,
        next,
    });
    // They can be there a moment later.
    if unread {
        return Ok(([(header::CACHE_CONTROL, SOON)], page).into_response());
    }
    Ok(page.into_response())
}

#[derive(Deserialize, JsonSchema)]
struct EditionQuery {
    /// How many songs the caller's album has.
    songs: Option<i64>,
}

async fn editions(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
    Query(q): Query<EditionQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let found = catalog::editions::read(&pool, p.id, q.songs.unwrap_or_default())
        .await
        .map_err(ApiError::unavailable)?;
    let body = serde_json::to_vec(&found).map_err(ApiError::unavailable)?;
    let tag = format!("\"{}\"", hex::encode(Sha256::digest(body)));
    shared::conditional(headers, tag, found, true)
}

#[derive(serde::Deserialize, JsonSchema)]
struct VersionQuery {
    title: String,
    also: String,
}

async fn recording_versions(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(q): Query<VersionQuery>,
) -> Result<Json<RecordingVersions>, ApiError> {
    if q.title.len() > 500 || q.also.len() > 500 {
        return Err(invalid());
    }
    catalog::editions::versions(&pool, id, &q.title, &q.also)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn barcode_releases(
    State(pool): State<PgPool>,
    Path(code): Path<String>,
) -> Result<Json<BarcodeReleases>, ApiError> {
    if !(8..=14).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    catalog::editions::barcode(&pool, &code)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn search_editions(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
) -> Result<Json<EditionsSearch>, ApiError> {
    let state = catalog::editions::search(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(EditionsSearch { state }))
}

async fn discography(
    State(pool): State<PgPool>,
    Path(p): Path<Identity>,
) -> Result<Json<catalog::discography::Discography>, ApiError> {
    let id = catalog::access::open_id(&pool, p.id)
        .await
        .map_err(ApiError::unavailable)?;
    catalog::discography::read(&pool, id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(absent)
}

async fn changes(
    State(pool): State<PgPool>,
    Query(cursor): Query<sync::Cursor>,
) -> Result<Json<sync::ChangePage>, ApiError> {
    if !cursor.valid() {
        return Err(invalid());
    }
    sync::changes(&pool, &cursor)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "reset_cursor"))
}
async fn batch(
    State(pool): State<PgPool>,
    Json(b): Json<sync::Batch>,
) -> Result<Json<Vec<sync::BatchStatus>>, ApiError> {
    if !b.valid() {
        return Err(invalid());
    }
    let lang = lookup::read_locale(b.language.as_deref()).ok_or_else(invalid)?;
    sync::batch(&pool, lang, &b.items)
        .await
        .map_err(ApiError::unavailable)
        .map(Json)
}
