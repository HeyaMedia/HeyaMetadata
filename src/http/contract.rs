//! Enrich aide's generated operations in one place. Both the CLI and the
//! HTTP endpoint serialize this exact spec. Local UUIDs are synthetic.
use aide::openapi::{
    Example, MediaType, OpenApi, Operation, ReferenceOr, Response, StatusCode, Tag,
};
use heya_metadata_api::{Edition, Hit};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const ID: &str = "10000000-0000-4000-8000-000000000001";
const RECEIPT: &str = "20000000-0000-4000-8000-000000000002";
const STREAM: &str = "30000000-0000-4000-8000-000000000003";
const RELEASE: &str = "40000000-0000-4000-8000-000000000004";
const CANDIDATE: &str = "50000000-0000-4000-8000-000000000005";
const LOOKUP_KEY: &str = "70000000-0000-4000-8000-000000000007";
const CORRELATION_ID: &str = "80000000-0000-4000-8000-000000000008";

pub(super) fn describe(spec: &mut OpenApi) {
    spec.tags = [
        ("Catalog", "Discover a title, read its saved snapshot and request individual sections. Use the same catalog UUID across these operations."),
        ("Movies", "The movie shortcuts use a numeric TMDB ID. Use discovery for a catalog UUID, cast, collections and additional sources."),
        ("TV", "Discover a series with `kind: tv`. Read its links with `relation=season`, then use `relation=episode` on a season. Open a saved link via its `entity_id`, or discover its `target` by kind and provider ID. TMDB seasons use `series/season` and episodes use `series/season/episode`. Season 0 contains specials."),
        ("Anime", "Discover a series with `kind: anime`. For original TMDB order, discover an `anime_season` using `ids.tmdb_order: 100565/1` or an `anime_episode` using `ids.tmdb_order: 100565/1/1`. For mapped order, request `section=numbering` on a series with a TVDB ID, then read `record.detail.data.season_order`. Open a mapped season by its `entity_id` and follow `/links?relation=episode`, or find a specific number on the series with `/links?order=thexem&season=2&number=1`. For an uncached episode, use the link's `target` to discover its original TMDB episode path. `relation=source_season` opens the original season. A mapped `cour` link supplies IDs for an explicit series section such as `anilist:116589`."),
        ("Music", "Discover an `artist`, then read its consolidated discography. With a Deezer ID, request `section=discography` for albums, `top_tracks` for recordings, or `similar` for related artists. Use `listenbrainz` or `lastfm_similar` on an artist or recording with a verified MusicBrainz ID. `apple_similar` requires an Apple Music token. Use `trakt` on a movie, TV or anime record with a verified IMDb ID. With a MusicBrainz ID, request `section=release_groups` for the first page of MusicBrainz release groups. Read `record.metrics` keys `musicbrainz.release_groups.through` and `musicbrainz.release_groups.total`. When more groups remain, request `release_groups:100`, then `release_groups:200`, in order, up to 2,000 groups. Read the resulting `release_group` links or use the discography. On a durable artist lookup, the optional `musicbrainz` section can look for a match from a known Deezer or Apple ID, and `release_groups` can request the first browse page. `lastfm` and `artwork` also use verified MusicBrainz IDs. Storefront sections use verified storefront IDs. A `release_group` can link to several `release` editions. Open the selected edition and follow `track` (MusicBrainz) or `store_track` (Apple Music and Deezer) links to recordings."),
        ("Requests", "Start a durable lookup for a library item. Read private completions in bulk or recover a lookup by ID. Once ready, follow that entity on the separate catalogue changes feed. Direct discovery and ensure calls use short-lived provider receipts."),
        ("Service", "Check process health, database readiness and aggregate counts."),
    ].into_iter().map(|(name, description)| Tag {
        name: name.into(),
        description: Some(description.into()),
        ..Default::default()
    }).collect();
    spec.info.description=Some(r#"## Getting started

Reads of the catalogue need no token and no sign-up. Lookups and their receipts belong to one installation, which makes its token itself: `open_` and 64 random hexadecimal digits. Keep it on your server and send it as the bearer. In **Authentication**, select bearer authentication and enter it. An operator can also give one out with `heya-metadata client add living-room`. Catalog IDs, receipt IDs and tokens in the examples are synthetic.

## Library lookups

1. Submit structured evidence and a unique key with `POST /v1/lookups`. Repeat the same key and payload if the response is lost. The worker fills all eligible sections using configured providers. You can also request specific sections.
2. Save a **202** request ID. Poll `GET /v1/completions` for lookups that finished asynchronously, or poll `GET /v1/lookups/{request_id}` using the delay in `Retry-After`. Status keeps terminal outcomes for 30 days.
3. For **needs_selection**, submit a fresh key and `evidence.kind`. Set `entity_id` to the local hit's `id`, or set `candidate` to the provider hit's token. Omit `evidence.ids` and `evidence.query`. For **ready**, read `/v1/catalog/{id}` and keep its ETag. Track later revisions via `GET /v1/changes` with a separate cursor.

## One-off discovery

1. Search saved titles using `GET /v1/search` or send all known identifiers to `POST /v1/discoveries`.
2. On **202**, poll the private `Location` after `Retry-After` seconds. Stop on ready, missing or failed. Once ready, repeat the discovery to verify all IDs.
3. For **needs_selection**, use a local hit's `id` or submit the chosen provider hit's `candidate` to `POST /v1/resolutions` within 15 minutes.
4. Save the resolved `entity_id`. Read `/v1/catalog/{id}` and keep its ETag. On **304**, keep the body and update freshness from the header. On **308**, use the survivor's UUID and retain the original-to-survivor mapping. Reading a record queues missing provider details for verified IDs. Existing requests and results are reused. Use `/ensure` to request one section explicitly.

## Languages

The default request is English (`en-US`). Read `available_languages` on a catalogue edition, then pass `?language=da-DK`, `fr-CA`, `ja-JP` or another listed locale. A listed `und` offers an untagged original title for local reads only. Title and overview are selected independently. An overview is in the language asked for, else in English, else in the original language of the title. Without one of these it is left out. Preserve `record.language` and `revision` together for batch comparison, and keep a separate ETag for each requested locale. GET requests never schedule provider work.

## Regional viewing options

Movies, TV series, anime and native TMDB seasons can include `record.watch`. Look up `regions.DK` for Denmark, for example. Its `offers` group ordered provider IDs by `stream`, `free`, `ads`, `rent` and `buy`. Resolve each ID in `watch.providers` for the name and relative TMDB logo path. Show the country and **JustWatch** attribution. Use the region's `url` on TMDB for rentals, purchases and any offer without a matching official `title_url`. A title URL opens the movie or series. It cannot establish availability by itself.

For episodes use their native TMDB season. TheXEM partitions use the source season. Only fall back to the series when the season lacks a watch observation. Empty `regions` means no offers were reported. Include `watch` in lookup sections or use `POST /v1/catalog/{id}/ensure?section=watch` on the movie, series or native season. Results are shared across languages.

## Broadcast schedules

Request `section=tvmaze` for TV or anime with a TVmaze, TVDB or IMDb ID. Read `record.detail.data.broadcast` for the original network or web channel, broadcast days, local time, time zone and previous or next episode when known. A premiere channel is independent of current streaming offers. Link to `source_url` and credit [TVmaze](https://www.tvmaze.com/api) under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).

## Images and credits

Use `artwork[].path` and `links[].image` for the provider's full image reference. Append a relative TMDB path to `https://image.tmdb.org/t/p/original`. Optional `thumbnail` and `image_thumbnail` fields are separate provider previews. The local browser selects CDN sizes for display without rewriting the original fields.

Fanart.tv artwork has an optional integer `likes` count. Within a category the highest counts come first. Zero means no likes and an absent field means the count was unavailable. A release group's selected Fanart cover can carry `image_likes` on its link. For cast and guest portraits use `GET /v1/catalog/{id}/links?relation=cast` or `relation=guest_stars`. TMDB supplies relative `image` paths like `/portrait.jpg` on the credit itself.

## Synchronization

Store the stream ID and advance the cursor only after applying a page. On **409 reset_cursor**, capture the new head first. For catalogue changes, compare local revisions with `/v1/batch`. For private completions, check outstanding lookup IDs by status. Then replay after the captured head. For **409 operator_retry_required**, stop automatic retries. A stale record can still be read."#.into());
    let Some(paths) = spec.paths.as_mut() else {
        return;
    };
    for (address, path) in &mut paths.paths {
        let Some(path) = path.as_item_mut() else {
            continue;
        };
        for operation in [&mut path.get, &mut path.post].into_iter().flatten() {
            document(address, operation);
        }
    }
}

fn document(path: &str, op: &mut Operation) {
    let id = op.operation_id.as_deref().unwrap_or_default();
    // Shared operations remain single routes and have one operationId.
    match id {
        "discover" | "catalogLinks" | "catalogSimilar" | "libraryRecommendations" => {
            op.tags.extend(["TV", "Anime", "Music"].map(String::from))
        }
        "artistDiscography" => op.tags = vec!["Music".into()],
        _ => {}
    }
    if let Some(media) = op
        .request_body
        .as_mut()
        .and_then(ReferenceOr::as_item_mut)
        .and_then(|b| b.content.get_mut("application/json"))
    {
        media.example = match id {
            "exchange" => Some(json!({"receipts":[RECEIPT]})),
            "musicCredits" => Some(json!({"recordings":[ID],"releases":[]})),
            "songFamilies" => Some(json!({"recordings":[ID]})),
            "discover" => {
                for item in kind_examples() {
                    named(media, item.kind, item.title, item.discovery());
                }
                None
            }
            "submitLookup" => {
                for (name, summary, body) in [
                    (
                        "artist",
                        "Resolve an artist and request optional sections",
                        json!({
                            "key": LOOKUP_KEY, "evidence":{"kind":"artist","ids":{"deezer":"121146382"}},
                            "sections":["musicbrainz","apple","discography"]
                        }),
                    ),
                    (
                        "title",
                        "Find candidates by title and year",
                        json!({
                            "key": "70000000-0000-4000-8000-000000000008", "evidence":{"kind":"movie","query":"The Matrix","year":1999}
                        }),
                    ),
                    (
                        "audiobook",
                        "Compare an audiobook edition with the saved catalog",
                        json!({
                            "key":"70000000-0000-4000-8000-000000000011",
                            "evidence":{"kind":"audiobook","query":"The Winter Ferry",
                                "language":"en-US","hints":{"book":{
                                    "format":"audiobook","authors":["Ada Berg"],
                                    "narrators":["Jo Holm"],"language":"da","published":"2024"
                                }}}
                        }),
                    ),
                    (
                        "local_selection",
                        "Confirm a local hit with a fresh key",
                        json!({
                            "key": "70000000-0000-4000-8000-000000000009", "evidence":{"kind":"movie"}, "entity_id": ID
                        }),
                    ),
                    (
                        "provider_selection",
                        "Confirm a provider hit with a fresh key",
                        json!({
                            "key": "70000000-0000-4000-8000-000000000010", "evidence":{"kind":"movie"}, "candidate": CANDIDATE
                        }),
                    ),
                ] {
                    named(media, name, summary, body);
                }
                None
            }
            "resolveCandidate" => Some(json!({"candidate":CANDIDATE})),
            "libraryRecommendations" => {
                Some(json!({"seeds":[ID],"exclude":[],"kinds":["anime"],"limit":20}))
            }
            "catalogBulk" => Some(json!({"ids":[ID],"language":"en-US","depth":1})),
            "catalogNames" => Some(json!({"ids":[ID]})),
            "albumSeries" => Some(json!({"albums":[ID]})),
            "animeRelations" => Some(json!({"ids":[ID]})),
            "catalogGenres" => Some(json!({"ids":[ID]})),
            "catalogExplicit" => Some(json!({"ids":[ID]})),
            "reach" => {
                Some(json!({"port":3070,"secret":"ab".repeat(32),"name":"heya.example.com"}))
            }
            "requestStatusBatch" => Some(json!([RECEIPT])),
            "catalogBatch" => Some(
                json!({"language":"en-US","items":[{"id":ID,"language":"en-US","revision":1}]}),
            ),
            _ => None,
        };
    }
    let conditional = matches!(id, "catalogDetail" | "getMovie");
    if conditional {
        op.parameters.push(serde_json::from_value(json!({
            "in":"header","name":"If-None-Match","description":"An ETag from an earlier read of this record and language.",
            "schema":{"type":"string"}
        })).expect("static conditional header"));
    }
    for p in op
        .parameters
        .iter_mut()
        .filter_map(ReferenceOr::as_item_mut)
    {
        let data = p.parameter_data_mut();
        data.example = match data.name.as_str() {
            "id" if matches!(id, "getMovie" | "ensureMovie") => Some(json!(603)),
            "id" if id == "studioTitles" => Some(json!("2")),
            "kind" if id == "studioTitles" => Some(json!("company")),
            "q" if id == "studioSearch" => Some(json!("Disney")),
            "genre" => Some(json!("Drama")),
            "group" => Some(json!("movies")),
            "id" => Some(json!(ID)),
            "request_id" => Some(json!(RECEIPT)),
            "q" if id == "animeTitles" => Some(json!("呪術廻戦")),
            "q" => Some(json!("The Matrix")),
            "relation" => Some(json!("cast")),
            "language" => Some(json!("en-US")),
            "kind" => Some(json!("movie")),
            "section" => Some(json!("detail")),
            "If-None-Match" => Some(etag_example(id)),
            _ => None,
        };
    }
    let Some(responses) = &mut op.responses else {
        return;
    };
    let responses = &mut responses.responses;
    // The private extractor wrapper normalizes 422 to 400 and uses the
    // service's JSON problem for media type, length, and timeout errors.
    // The check of a port needs no token, and its answer is private as well.
    let kept = super::keep::open(path);
    let private = path.starts_with("/v1/") && !path.starts_with("/v1/documents/");
    if private {
        responses.shift_remove(&StatusCode::Code(422));
        if let Some(problem) = responses.get(&StatusCode::Code(400)).cloned() {
            responses.insert(StatusCode::Code(408), problem.clone());
            if op.request_body.is_some() {
                responses.insert(StatusCode::Code(413), problem.clone());
                responses.insert(StatusCode::Code(415), problem);
            }
        }
        if matches!(
            id,
            "search"
                | "studioSearch"
                | "genres"
                | "genreTitles"
                | "animeTitles"
                | "discover"
                | "catalogBatch"
                | "catalogChanges"
                | "lookupCompletions"
                | "clientLimits"
        ) {
            responses.shift_remove(&StatusCode::Code(404));
        }
    }
    for (status, item) in responses.iter_mut() {
        let (StatusCode::Code(n), Some(res)) = (status, item.as_item_mut()) else {
            continue;
        };
        header(
            res,
            "X-Request-Id",
            "Request correlation ID.",
            json!(CORRELATION_ID),
            true,
        );
        if private {
            header(
                res,
                "Cache-Control",
                if kept {
                    "How long everybody may hold this answer. Errors and what is still being fetched are not stored."
                } else {
                    "Private API responses cannot be stored by HTTP caches."
                },
                json!(if kept && matches!(n, 200 | 304) {
                    "public, max-age=300, stale-while-revalidate=86400"
                } else {
                    "private, no-store"
                }),
                true,
            );
        }
        match n {
            200 | 304 if conditional => {
                header(
                    res,
                    "ETag",
                    "Opaque revision tag for this representation.",
                    etag_example(id),
                    true,
                );
                header(
                    res,
                    "X-Heya-Freshness",
                    "Fresh or stale source state at read time.",
                    json!("fresh"),
                    true,
                );
            }
            200 if id == "submitLookup" => header(
                res,
                "Location",
                "Canonical /v1/catalog/{id} path when ready.",
                json!(format!("/v1/catalog/{ID}")),
                false,
            ),
            202 => {
                let resource = if id == "submitLookup" {
                    "lookups"
                } else {
                    "requests"
                };
                header(
                    res,
                    "Location",
                    "Private status path for this request.",
                    json!(format!("/v1/{resource}/{RECEIPT}")),
                    true,
                );
                header(
                    res,
                    "Retry-After",
                    "Minimum delay in seconds before polling.",
                    json!(2),
                    true,
                );
            }
            308 => header(
                res,
                "Location",
                "Current catalog record after an identity correction.",
                json!(format!("/v1/catalog/{ID}?language=en-US")),
                true,
            ),
            401 => header(
                res,
                "WWW-Authenticate",
                "Bearer authentication is required.",
                json!("Bearer"),
                true,
            ),
            _ => {}
        }
        if id == "submitLookup" && matches!(n, 200 | 202 | 204 | 429) {
            for (name, description, value) in [
                ("Heya-Queue-Open", "Requests waiting on providers.", 12),
                (
                    "Heya-Queue-Limit",
                    "New provider requests are refused here.",
                    100,
                ),
                ("Heya-Request-Limit", "Requests in progress at once.", 24),
                (
                    "Heya-Requests-Remaining",
                    "Requests that may start now.",
                    23,
                ),
            ] {
                header(res, name, description, json!(value), true);
            }
            if *n == 429 {
                header(
                    res,
                    "Retry-After",
                    "Seconds to hold further lookups.",
                    json!(10),
                    true,
                );
            }
        }
        res.description = match n {
            200 => op.summary.as_deref().unwrap_or("Success"),
            202 => "Request accepted. Poll the private receipt.",
            204 => "Needs a queue place, which the request declined. Nothing was recorded.",
            304 => "The saved revision is unchanged. Freshness may have changed.",
            308 => "The identity was merged. Follow the local Location path.",
            400 => "Invalid parameters or JSON body.",
            401 => "Missing, unknown or revoked token.",
            404 if id == "resolveCandidate" => {
                "Candidate unknown, expired or owned by another installation."
            }
            404 if id == "submitLookup" => "Candidate or selected catalog record is unavailable.",
            404 if matches!(id, "requestStatus" | "lookupStatus") => {
                "Request unknown, expired or owned by another installation."
            }
            404 if id == "ensureMovie" => {
                "Provider reported the movie missing, or no snapshot is available."
            }
            404 => "No saved record for this identifier and operation.",
            408 => "Request timed out.",
            409 if id == "lookupCompletions" => {
                "Private cursor invalid. Reconcile outstanding requests."
            }
            409 if id == "submitLookup" => "The same key was used for different evidence.",
            409 if id == "catalogChanges" => {
                "Stream changed or cursor is ahead. Reconcile cached IDs."
            }
            409 => "Provider retry budget exhausted. An operator must retry.",
            410 => "This identity has been retired.",
            413 => "Body exceeds the request size limit.",
            415 => "Send application/json or a JSON media type.",
            429 if id == "reach" => "Too many checks. Wait a minute.",
            429 => "Admission queue full. Back off before submitting more work.",
            503 if is_submission(id) => "Service unavailable or requested provider paused.",
            503 => "Service unavailable.",
            _ => "Request failed.",
        }
        .to_owned();
        if let Some(media) = res.content.get_mut("application/json") {
            response_examples(media, id, *n);
        }
    }
}

fn header(res: &mut Response, name: &str, description: &str, example: Value, required: bool) {
    let schema = match name {
        "Retry-After" => json!({"type":"integer","minimum":1}),
        "X-Request-Id" => json!({"type":"string","format":"uuid"}),
        "X-Heya-Freshness" => json!({"type":"string","enum":["fresh","stale"]}),
        _ => json!({"type":"string"}),
    };
    res.headers.insert(
        name.into(),
        serde_json::from_value(json!({
            "description":description, "required":required, "schema":schema, "example":example
        }))
        .expect("static response header"),
    );
}

fn etag_example(id: &str) -> Value {
    let prefix = if id == "getMovie" {
        "tmdb-603".to_owned()
    } else {
        format!("{ID}-en-US")
    };
    json!(format!("\"{prefix}-en-US-1\""))
}

fn is_submission(id: &str) -> bool {
    matches!(
        id,
        "discover"
            | "resolveCandidate"
            | "catalogDetail"
            | "catalogEnsure"
            | "ensureMovie"
            | "submitLookup"
    )
}

fn named(media: &mut MediaType, name: &str, summary: &str, value: Value) {
    media.examples.insert(
        name.into(),
        ReferenceOr::Item(Example {
            summary: Some(summary.into()),
            value: Some(value),
            ..Default::default()
        }),
    );
}

struct KindExample {
    kind: &'static str,
    title: &'static str,
    scheme: &'static str,
    value: &'static str,
    detail: Option<Value>,
}

impl KindExample {
    fn discovery(&self) -> Value {
        let mut body =
            json!({"kind":self.kind,"ids":{(self.scheme):self.value},"language":"en-US"});
        if self.kind == "movie" {
            body["ids"]["imdb"] = json!("tt0133093");
        }
        body
    }

    fn edition(&self) -> Value {
        let mut detail = json!({"kind":self.kind});
        if let Some(data) = &self.detail {
            detail["data"] = data.clone();
        }
        let language = if self.scheme.starts_with("tmdb") {
            "en-US"
        } else {
            "und"
        };
        let locales = if language == "und" {
            vec![]
        } else {
            vec![language]
        };
        wire::<Edition>(json!({"revision":1,"available_languages":locales,"record":{
            "id":ID,"title":self.title,"language":language,"ids":self.discovery()["ids"],
            "aliases":[],"genres":[],"ratings":[],"artwork":[],"detail":detail,
            "counts":{},"evidence":{},"policy":1
        }}))
    }
}

fn kind_examples() -> [KindExample; 16] {
    [
        (
            "movie",
            "The Matrix",
            "tmdb",
            "603",
            Some(json!({"runtime":136})),
        ),
        (
            "tv",
            "Breaking Bad",
            "tmdb",
            "1396",
            Some(json!({"seasons":5})),
        ),
        (
            "season",
            "Breaking Bad · Season 1",
            "tmdb_order",
            "1396/1",
            Some(json!({
                "series_id":"1396","number":1,"episode_count":7
            })),
        ),
        (
            "episode",
            "Pilot",
            "tmdb_order",
            "1396/1/1",
            Some(json!({
                "series_id":"1396","season":1,"episode":1
            })),
        ),
        (
            "anime",
            "86 EIGHTY-SIX",
            "tmdb",
            "100565",
            Some(json!({"original_language":"ja"})),
        ),
        (
            "anime_season",
            "86 · Season 1",
            "tmdb_order",
            "100565/1",
            Some(json!({
                "series_id":"100565","number":1,"episode_count":23
            })),
        ),
        (
            "anime_episode",
            "Undertaker",
            "tmdb_order",
            "100565/1/1",
            Some(json!({
                "series_id":"100565","season":1,"episode":1
            })),
        ),
        (
            "artist",
            "Ado",
            "musicbrainz",
            "e134b52f-2e9e-4734-9bc3-bea9648d1fa1",
            Some(json!({
                "category":"Person","country":"JP"
            })),
        ),
        (
            "release_group",
            "Abbey Road",
            "musicbrainz",
            "9162580e-5df4-32de-80cc-f45a8d8a9b1d",
            Some(json!({
                "primary_type":"Album","secondary_types":[]
            })),
        ),
        (
            "release",
            "UTA'S SONGS ONE PIECE FILM RED",
            "apple",
            "1636446787",
            Some(json!({"primary_type":"Album","media":[]})),
        ),
        (
            "recording",
            "Come Together",
            "musicbrainz",
            "485bbe7f-d0f7-4ffe-8adb-0f1093dd2dbf",
            Some(json!({
                "duration_ms":259000,"isrcs":[]
            })),
        ),
        (
            "work",
            "Symphony No. 5",
            "openopus",
            "16406",
            Some(json!({"category":"Symphony","iswcs":[],"languages":[]})),
        ),
        (
            "book",
            "The Winter Ferry",
            "openlibrary",
            "OL123456M",
            Some(json!({"format":"ebook","authors":["Ada Berg"],"language":"da"})),
        ),
        (
            "audiobook",
            "The Winter Ferry",
            "asin",
            "B000000001",
            Some(json!({"format":"audiobook","authors":["Ada Berg"],"narrators":["Jo Holm"]})),
        ),
        (
            "person",
            "Keanu Reeves",
            "tmdb",
            "6384",
            Some(json!({"department":"Acting"})),
        ),
        ("collection", "The Matrix Collection", "tmdb", "2344", None),
    ]
    .map(|(kind, title, scheme, value, detail)| KindExample {
        kind,
        title,
        scheme,
        value,
        detail,
    })
}

fn wire<T: DeserializeOwned + Serialize>(body: Value) -> Value {
    // Include the defaults and nulls the writer emits. The contract test
    // checks the result; a bad static example must not stop the API.
    serde_json::from_value::<T>(body.clone())
        .and_then(serde_json::to_value)
        .unwrap_or(body)
}

fn local_hit() -> Value {
    wire::<Hit>(json!({"id":ID,"kind":"movie","title":"The Matrix","date":"1999-03-31"}))
}

fn provider_hit(kind: &str, title: &str) -> Value {
    wire::<Hit>(json!({"candidate":CANDIDATE,"kind":kind,"title":title}))
}

fn store_hit() -> Value {
    wire::<Hit>(json!({
        "candidate":CANDIDATE, "kind":"recording", "title":"Example Artist — Example recording",
        "store":{
            "provider":"deezer", "id":"123456789", "title":"Example recording",
            "artists":["Example Artist"], "duration_ms":217000, "isrc":"XXAAA2400001"
        }
    }))
}

fn response_examples(media: &mut MediaType, id: &str, status: u16) {
    match (status, id) {
        (200, "catalogDetail") => {
            for item in kind_examples() {
                named(media, item.kind, item.title, item.edition());
            }
        }
        (200, "discover" | "resolveCandidate" | "catalogEnsure") => {
            named(
                media,
                "resolved",
                "Catalog record available",
                json!({"state":"resolved","entity_id":ID}),
            );
            if id == "discover" {
                named(
                    media,
                    "local_selection",
                    "Local hit with a catalog UUID",
                    json!({
                        "state":"needs_selection","candidates":[local_hit()]
                    }),
                );
            }
            if id == "discover" {
                let hit = provider_hit("movie", "The Matrix");
                named(
                    media,
                    "provider_selection",
                    "Provider hit with a private candidate token",
                    json!({
                        "state":"needs_selection","candidates":[hit]
                    }),
                );
            }
            if id == "discover" {
                named(
                    media,
                    "store_selection",
                    "Songs that only a store knows, without a MusicBrainz ID",
                    json!({"state":"needs_selection","candidates":[store_hit()]}),
                );
            }
            named(media, "no_match", "No result", json!({"state":"no_match"}));
        }
        (200, "submitLookup" | "lookupStatus") => {
            named(
                media,
                "ready",
                "Catalog record available",
                json!({"state":"ready","request_id":RECEIPT,"entity_id":ID}),
            );
            named(
                media,
                "needs_selection",
                "Confirm one hit using a fresh intent key",
                json!({
                    "state":"needs_selection","request_id":RECEIPT,"candidates":[provider_hit("movie", "The Matrix")]
                }),
            );
            named(
                media,
                "store_selection",
                "Songs that only a store knows, without a MusicBrainz ID",
                json!({"state":"needs_selection","request_id":RECEIPT,"candidates":[store_hit()]}),
            );
            named(
                media,
                "no_match",
                "No result",
                json!({"state":"no_match","request_id":RECEIPT}),
            );
            named(
                media,
                "failed",
                "Supplied IDs could not be verified",
                json!({
                    "state":"failed","request_id":RECEIPT,"error_code":"identity_conflict"
                }),
            );
            if id == "lookupStatus" {
                named(
                    media,
                    "pending",
                    "Lookup is still in progress",
                    json!({"state":"pending","request_id":RECEIPT}),
                );
            }
        }
        (400, "getMovie" | "ensureMovie") => {
            problem(
                media,
                "invalid_movie_or_language",
                "Movie ID must be positive and language must be supported",
            );
            problem(
                media,
                "invalid_parameters",
                "Path or query could not be parsed",
            );
        }
        (404, "ensureMovie") => {
            problem(
                media,
                "upstream_not_found",
                "Movie is missing at the provider",
            );
            problem(media, "not_cached", "Movie snapshot is unavailable");
        }
        (503, id) if is_submission(id) => {
            problem(
                media,
                "service_unavailable",
                "Service dependency unavailable",
            );
            problem(media, "provider_paused", "Provider admission paused");
        }
        _ => media.example = example(id, status),
    }
}

fn problem(media: &mut MediaType, code: &str, summary: &str) {
    named(media, code, summary, json!({"code":code}));
}

fn example(id: &str, status: u16) -> Option<Value> {
    if status >= 400 {
        let code = match status {
            400 => "invalid_parameters",
            401 => "invalid_token",
            404 if matches!(id, "requestStatus" | "lookupStatus") => "request_not_found",
            404 if id == "submitLookup" => "candidate_not_found",
            404 => "not_cached",
            408 => "request_timeout",
            409 if matches!(id, "catalogChanges" | "lookupCompletions") => "reset_cursor",
            409 if id == "submitLookup" => "idempotency_conflict",
            409 => "operator_retry_required",
            410 => "retired",
            413 => "payload_too_large",
            415 => "expected_json",
            429 if id == "reach" => "too_many_requests",
            429 => "queue_full",
            503 => "service_unavailable",
            _ => return None,
        };
        return Some(json!({"code":code}));
    }
    if status == 202 {
        return Some(if id == "ensureMovie" {
            json!({"request_id":RECEIPT})
        } else {
            json!({"state":"pending","request_id":RECEIPT})
        });
    }
    use heya_metadata_api::{
        BatchStatus, ChangePage, Discography, Explanation, LinkPage, Progress, Snapshot,
    };

    Some(match id {
        "studioSearch" => {
            json!({"items":[{"kind":"company","value":"2","name":"Disney","titles":1}],"next":null})
        }
        "studioTitles" => {
            json!({"studio":{"kind":"company","value":"2","name":"Disney","titles":1},"items":[{"id":ID,"kind":"movie","title":"Example","date":"2026"}],"next":null})
        }
        "catalogSimilar" | "libraryRecommendations" => json!({"total":1,"items":[{
            "id":null,"kind":"anime","title":"Sample anime","saved":false,"image":null,
            "seed_count":1,"provider_count":1,"target":{"kind":"anime","scheme":"anilist","value":"1"},
            "because":[{"seed":ID,"provider":"anilist","rank":1,"direction":"outgoing","relation":"recommendation","score":32.0,
                "target":{"kind":"anime","scheme":"anilist","value":"1"}}]
        }]}),
        "artistConnections" => {
            json!({"center":{"key":ID,"id":ID,"kind":"artist","title":"Ado","image":null,"class":"center","summary":"","saved":true,"ambiguous":false,"providers":[],"evidence":[]},"classes":[],"nodes":[]})
        }
        "genres" => json!({"items":[{"name":"Drama","titles":1}],"next":null}),
        "genreTitles" => {
            json!({"items":[{"id":ID,"kind":"movie","title":"Example","date":"2026"}],"next":null})
        }
        "liveness" => json!({"status":"live"}),
        "readiness" => json!({"status":"ready"}),
        "recentActivity" => wire::<super::activity::Activity>(
            json!({"jobs":[], "throughput":{"completed_5m":0,"failed_5m":0,"completed_1h":0}}),
        ),
        "statistics" => {
            json!({"service":"heya-metadata","version":crate::VERSION,"schedules":[],"queue":{"waiting":0,"running":0,"discarded":0},
            "catalog":{"movies":1,"tv":0,"anime":0,"music":0,"total":1},"providers":[],
            "movies":{"cached":1,"fresh":1,"missing":0,"failed":0},"provider_paused":false,"cooldown_seconds":0})
        }
        "getMovie" | "ensureMovie" => wire::<Snapshot>(
            json!({"language":"en-US","revision":1,"movie":{"id":603,"title":"The Matrix","runtime":136,"genres":[{"id":28,"name":"Action"}]}}),
        ),
        "requestStatus" => {
            wire::<Progress>(json!({"state":"ready","attempts":1,"revision":1,"entity_id":ID}))
        }
        "clientLimits" => {
            json!({"queue_open":12,"queue_limit":100,"requests_open":1,"request_limit":24})
        }
        "lookupCompletions" => {
            json!({"stream_id":STREAM,"next":1,"head":1,"completions":[{"seq":1,"result":{"state":"ready","request_id":RECEIPT,"entity_id":ID}}]})
        }
        "recordingMatches" => {
            json!([{"id":ID,"title":"New Genesis","provider":"apple","duration_ms":226813,"confidence":80,"shared_isrc":false}])
        }
        "animeTitles" => {
            json!([{"anidb":"15275","title":"Jujutsu Kaisen","matched":"呪術廻戦","language":"ja","series":[ID]}])
        }
        "search" => json!([local_hit()]),
        "catalogSources" => wire::<Explanation>(
            json!({"result":kind_examples()[0].edition(),"sources":[{"provider":"tmdb","external":"603","language":"en-US",
          "state":"ready","attempts":1,"fresh":true,"revision":1,"adapter":1,"deferred":false}]}),
        ),
        "catalogLinks" => wire::<LinkPage>(
            json!({"revision":1,"links":[{"relation":"cast","source":"tmdb","title":"Keanu Reeves",
            "target":{"kind":"person","scheme":"tmdb","value":"6384"},"entity_id":RELEASE,"character":"Neo"}],"next":null}),
        ),
        "artistDiscography" => wire::<Discography>(
            json!({"artist_id":ID,"items":[{"title":"Zanmu","date":"2024-07-10","category":"albums",
            "aliases":["残夢"],"grouped_by":["cross_script_date"],"track_lists":[],"confidence":75,
            "versions":[{"entity_id":RELEASE,"source":"apple","title":"Zanmu","relation":"store_release"},
                        {"entity_id":"60000000-0000-4000-8000-000000000006","source":"musicbrainz","title":"残夢","relation":"release_group"}]}]}),
        ),
        "artistMemberships" => wire::<heya_metadata_api::ArtistMemberships>(
            json!({"artist_id":ID,"kind":"group","members":[{"id":null,"musicbrainz":null,"name":"Nobody Special",
            "instruments":["drums"],"began":"2001","ended":null,"current":true,"original":true,
            "source":"musicbrainz"}],"groups":[]}),
        ),
        "artistGuests" => {
            wire::<heya_metadata_api::ArtistGuests>(json!({"artist_id":ID,"guests":[RELEASE]}))
        }
        "artistMoveProof" => wire::<heya_metadata_api::MoveProof>(
            json!({"artist_id":ID,"credited":false,"page_proven":true,"page_disputed":false}),
        ),
        "artistConcerts" => {
            wire::<heya_metadata_api::ArtistConcerts>(json!({"artist_id":ID,"reading":false,
                "sources":[{"provider":"setlistfm","name":"setlist.fm","url":"https://www.setlist.fm/setlists/example.html","read_at":"2026-12-28T12:00:00Z"}],
                "coming":[],
                "past":[{"provider":"setlistfm","id":"63de4613","day":"2026-11-20","status":"over","tour":"Example Tour","venue":"Example Hall","city":"Copenhagen","country":"DK",
                    "url":"https://www.setlist.fm/setlist/example.html","songs":[{"title":"Example Song","part":"Encore","tape":false}]}]}))
        }
        "itemFacts" => wire::<heya_metadata_api::ItemFacts>(
            json!({"item_id":ID,"soundtracks":[{"id":RELEASE,"kind":"album","title":"Example Film: The Score",
            "date":"2026-12-28","people":[{"id":ID,"kind":"artist","title":"Example Artist"}]}],
            "awards":{"won":1,"nominated":1,"list":[{"name":"Example Award for Best Film","won":true,"year":2026,
                "people":[{"id":ID,"kind":"person","title":"Nobody Special"}]}]},
            "based_on":[{"kind":"book","title":"Example Book","people":[{"kind":"person","title":"Example Author"}]}],
            "sources":[{"facts":"soundtracks","name":"MusicBrainz","url":"https://musicbrainz.org/","license":"CC0"}]}),
        ),
        "artistNews" => wire::<heya_metadata_api::ArtistNews>(
            json!({"artist_id":ID,"stories":[{"title":"Example Artist Announces A Tour","url":"https://stereogum.com/1/example/",
            "published_at":"2026-12-28T12:00:00Z","paper":"Stereogum","paper_url":"https://stereogum.com/"}]}),
        ),
        "artistVideos" => wire::<heya_metadata_api::ArtistVideos>(
            json!({"artist_id":ID,"videos":[{"youtube":"abcdefghijk","title":"Harbor","recording":ID,
            "featured":false}]}),
        ),
        "barcodeReleases" => wire::<heya_metadata_api::BarcodeReleases>(
            json!({"releases":[{"id":RELEASE,"group":null,"title":"Harbor","artists":["Nobody Special"]}]}),
        ),
        "recordingVersions" => wire::<heya_metadata_api::RecordingVersions>(
            json!({"recordings":[{"id":ID,"title":"Harbor","disambiguation":"live","length_ms":201000,
            "albums":["Harbor Nights"]}]}),
        ),
        "albumEditions" => wire::<heya_metadata_api::ReleaseEditions>(
            json!({"editions":[{"id":RELEASE,"title":"Harbor","songs":[{"title":"Harbor","disc":1,
            "position":1,"duration_ms":201000}]}],"more":false}),
        ),
        "searchAlbumEditions" => {
            wire::<heya_metadata_api::EditionsSearch>(json!({"state":"pending"}))
        }
        "musicCredits" => wire::<heya_metadata_api::CreditPage>(
            json!({"recordings":{(ID):{"credits":[{"role":"producer","attributes":[],"name":"Nobody Special",
            "artist":RELEASE}],"works":[]}},"releases":{}}),
        ),
        "songFamilies" => {
            json!({(ID):{"works":[{"id":RELEASE,"title":"Harbor","cover":false,"original":null,
            "total":1,"items":[{"id":RELEASE,"title":"Harbor","artists":[{"id":ID,"name":"Nobody Special"}],
            "year":1995,"releases":2,"marks":["cover"]}]}],"links":[]}})
        }
        "exchange" => wire::<heya_metadata_api::ExchangePage>(json!({})),
        "stoppedProviders" => json!([]),
        "viewingOrders" => json!({"collections":[]}),
        "charts" => json!({"charts":[{"path":"movies/trending","kind":"movie","count":100,
            "updated_at":"2026-01-01T06:00:00Z"}],
            "genres":{"movies":[{"id":18,"name":"Drama","logo":null,"path":"movies/genre/18"}],"shows":[]},
            "studios":[],"networks":[]}),
        "chart" => {
            json!({"path":"movies/trending","name":null,"updated_at":"2026-01-01T06:00:00Z","next":40,"items":[
            {"position":1,"kind":"movie","id":ID,"ids":{"tmdb":"77"},"anime":null,"title":"Harbor","artist":null,
             "date":"2026-01-01","overview":"A harbor at night.","poster":null,"backdrop":null,
             "rating":7.5,"votes":120,"genres":["Drama"]}]})
        }
        "chartOf" => {
            json!({"path":"movies/genre/18","name":"Drama","updated_at":"2026-01-01T06:00:00Z","next":40,"items":[
            {"position":1,"kind":"movie","id":ID,"ids":{"tmdb":"77"},"anime":null,"title":"Harbor","artist":null,
             "date":"2026-01-01","overview":"A harbor at night.","poster":null,"backdrop":null,
             "rating":7.5,"votes":120,"genres":["Drama"]}]})
        }
        "document" => json!({"id":ID,"language":"en-US","version":"1","items":[]}),
        "catalogBulk" => json!({
            "items":[{"edition":kind_examples()[0].edition(),"links":[],"etag":etag_example("catalogDetail")}],
            "pending":{},"busy":[],"unavailable":[],"deferred":[]
        }),
        "albumSeries" => json!([{"id":ID,"title":"Night Trains","albums":[
            {"id":RELEASE,"release":false,"title":"Night Trains, Vol. 1","year":1997,"number":"1"}]}]),
        "catalogNames" => {
            json!([{"id":ID,"names":[{"name":"Heavy Rotation","language":"ja","source":"release"}]}])
        }
        "animeRelations" => json!([{"id":ID,"related":[
            {"id":RELEASE,"relation":"Sequel","kind":"show","format":"TV Series",
             "title":"Harbor Nights 2","date":"2027-01-09",
             "record":{"id":ID,"kind":"show","title":"Harbor Nights","season":2}}]}]),
        "catalogGenres" => json!([{"id":ID,"genres":["Rock","Alternative Rock"]}]),
        "catalogExplicit" => json!([ID]),
        "reach" => json!({"address":"203.0.113.7","open":true,"same_address":false,
            "leads_here":true,"secure":true}),
        "requestStatusBatch" => {
            json!({(RECEIPT):{"state":"ready","attempts":1,"revision":1,"entity_id":ID}})
        }
        "catalogBatch" => wire::<Vec<BatchStatus>>(
            json!([{"id":ID,"language":"en-US","revision":1,"state":"unchanged"}]),
        ),
        "catalogChanges" => wire::<ChangePage>(
            json!({"stream_id":STREAM,"head":1,"next":1,"changes":[{"entity_id":ID,"seq":1,"revision":1,"language":"en-US","action":"upsert"}]}),
        ),
        _ => return None,
    })
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use heya_metadata_api::*;
    use serde_json::Value;

    use crate::http::shared::PendingDecision;

    fn examples(media: &Value) -> Vec<&Value> {
        match (media.get("example"), media.get("examples")) {
            (Some(value), None) => vec![value],
            (None, Some(named)) => named
                .as_object()
                .unwrap()
                .values()
                .map(|example| &example["value"])
                .collect(),
            _ => panic!("expected either a single example or named examples: {media}"),
        }
    }

    #[test]
    fn kind_tags_match_requests_responses_and_dispatch_examples() {
        let doc = serde_json::to_value(crate::http::documented().1).unwrap();
        let models = &doc["components"]["schemas"];
        let kind_values = |values: &Value| {
            values
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_owned())
                .collect::<BTreeSet<_>>()
        };
        let kinds = BTreeSet::from_iter(KINDS.map(str::to_owned));
        assert_eq!(kinds.len(), 16);
        assert_eq!(
            kind_values(&models["Discovery"]["properties"]["kind"]["enum"]),
            kinds
        );
        let details = models["Detail"]["oneOf"].as_array().unwrap();
        assert_eq!(details.len(), kinds.len());
        assert_eq!(
            details
                .iter()
                .map(|branch| {
                    branch["properties"]["kind"]["const"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect::<BTreeSet<_>>(),
            kinds
        );
        assert_eq!(
            models["Lookup"]["properties"]["evidence"]["$ref"],
            "#/components/schemas/Discovery"
        );

        let requests = doc["paths"]["/v1/discoveries"]["post"]["requestBody"]["content"]["application/json"]["examples"].as_object().unwrap();
        let responses = doc["paths"]["/v1/catalog/{id}"]["get"]["responses"]["200"]["content"]["application/json"]["examples"].as_object().unwrap();
        assert_eq!(requests.keys().cloned().collect::<BTreeSet<_>>(), kinds);
        assert_eq!(responses.keys().cloned().collect::<BTreeSet<_>>(), kinds);
        for kind in kinds {
            let d: Discovery = serde_json::from_value(requests[&kind]["value"].clone()).unwrap();
            let body = &responses[&kind]["value"];
            let edition: Edition = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(d.kind, kind);
            assert_eq!(edition.record.ids, d.ids);
            assert_eq!(body["record"]["detail"]["kind"], kind);
            assert_eq!(
                body["record"]["detail"].get("data").is_none(),
                kind == "collection"
            );
            if matches!(kind.as_str(), "book" | "audiobook") {
                continue; // Reviewed imports have no provider dispatch key.
            }
            let key = crate::catalog::lookup::primary(&kind, &d.ids, "en-US").unwrap();
            assert_eq!(key.kind, kind);
            assert_eq!(edition.record.language, key.language);
        }
    }

    #[test]
    fn generated_contract_and_examples_match_the_wire_types() {
        let doc = serde_json::to_value(crate::http::documented().1).unwrap();
        let models = doc["components"]["schemas"].as_object().unwrap();
        for key in [
            "MovieOptions",
            "CatalogLanguage",
            "EnsureOptions",
            "Release",
            "DiscographyItem",
            "ChangePage",
            "LinkPage",
        ] {
            assert!(models.contains_key(key), "{key}");
        }
        assert!(
            !models
                .keys()
                .any(|name| name.ends_with(|c: char| c.is_ascii_digit()))
        );
        assert_eq!(models["Decision"]["required"], serde_json::json!(["state"]));
        let paths = &doc["paths"];
        let mut operation_ids = BTreeSet::new();
        for (path, methods) in paths.as_object().unwrap() {
            for op in methods.as_object().unwrap().values() {
                let id = op["operationId"].as_str().unwrap();
                assert!(operation_ids.insert(id), "{id}");
                // Only what belongs to one installation needs to know which it is.
                let own = [
                    "discover",
                    "resolveCandidate",
                    "searchAlbumEditions",
                    "catalogEnsure",
                    "ensureMovie",
                    "requestStatus",
                    "requestStatusBatch",
                    "submitLookup",
                    "lookupStatus",
                    "clientLimits",
                    "lookupCompletions",
                ];
                let token = serde_json::json!({"serverToken":[]});
                // Anybody may read these, and a server says who it is to have them asked.
                if ["exchange", "artistConcerts"].contains(&id) {
                    assert_eq!(op["security"], serde_json::json!([token, {}]));
                } else if own.contains(&id) {
                    assert_eq!(op["security"], serde_json::json!([token]), "{id}");
                } else {
                    assert!(op["security"].is_null(), "{id}");
                }
                let params = op["parameters"].as_array();
                assert_eq!(
                    params.is_some_and(|p| p.iter().any(|v| v["name"] == "section")),
                    id == "catalogEnsure"
                );
                let check = |schema: &Value, body: &Value| {
                    let name = schema["$ref"]
                        .as_str()
                        .and_then(|s| s.rsplit('/').next())
                        .unwrap_or("array");
                    macro_rules! validate {
                        ($t:ty) => {
                            serde_json::from_value::<$t>(body.clone()).map(|_| ())
                        };
                    }
                    match name {
                        "Discovery" => validate!(Discovery),
                        "Lookup" => validate!(Lookup),
                        "LookupResult" => validate!(LookupResult),
                        "CompletionPage" => validate!(CompletionPage),
                        "Selection" => validate!(Selection),
                        "Batch" => validate!(Batch),
                        "CatalogBulk" => validate!(CatalogBulk),
                        "NameIds" => validate!(NameIds),
                        "GenreIds" => validate!(GenreIds),
                        "CatalogBulkPage" => validate!(CatalogBulkPage),
                        "array" if id == "requestStatusBatch" && schema["type"] == "object" => {
                            validate!(std::collections::BTreeMap<uuid::Uuid, Progress>)
                        }
                        "array" if id == "requestStatusBatch" => validate!(Vec<uuid::Uuid>),
                        "array" if id == "catalogNames" => validate!(Vec<ItemNames>),
                        "array" if id == "albumSeries" => validate!(Vec<AlbumSeries>),
                        "array" if id == "animeRelations" => validate!(Vec<AnimeRelations>),
                        "array" if id == "catalogGenres" => validate!(Vec<ItemGenres>),
                        "array" if id == "songFamilies" => {
                            validate!(std::collections::BTreeMap<uuid::Uuid, SongFamily>)
                        }
                        "array" if id == "catalogExplicit" => validate!(Vec<uuid::Uuid>),
                        "ReachRequest" => validate!(crate::http::reach::Ask),
                        "Reach" => validate!(crate::http::reach::Reach),
                        "Problem" => validate!(Problem),
                        "Decision" => validate!(Decision),
                        "PendingDecision" => validate!(PendingDecision),
                        "Receipt" => validate!(Receipt),
                        "Edition" => validate!(Edition),
                        "Progress" => validate!(Progress),
                        "Explanation" => validate!(Explanation),
                        "LinkPage" => validate!(LinkPage),
                        "ChangePage" => validate!(ChangePage),
                        "Discography" => validate!(Discography),
                        "ClientLimits" => validate!(ClientLimits),
                        "Document" => validate!(Document),
                        "ViewingOrders" => validate!(ViewingOrders),
                        "Charts" => validate!(crate::http::charts::Charts),
                        "Chart" => validate!(crate::http::charts::Chart),
                        "array" if id == "stoppedProviders" => validate!(Vec<StoppedProvider>),
                        "Exchange" => validate!(Exchange),
                        "ExchangePage" => validate!(ExchangePage),
                        "CreditRequest" => validate!(CreditRequest),
                        "FamilyRequest" => validate!(FamilyRequest),
                        "SeriesRequest" => validate!(SeriesRequest),
                        "CreditPage" => validate!(CreditPage),
                        "BarcodeReleases" => validate!(BarcodeReleases),
                        "RecordingVersions" => validate!(RecordingVersions),
                        "ReleaseEditions" => validate!(ReleaseEditions),
                        "EditionsSearch" => validate!(EditionsSearch),
                        "ArtistMemberships" => validate!(ArtistMemberships),
                        "ArtistVideos" => validate!(ArtistVideos),
                        "ArtistConcerts" => validate!(ArtistConcerts),
                        "ArtistNews" => validate!(ArtistNews),
                        "ItemFacts" => validate!(ItemFacts),
                        "MoveProof" => validate!(MoveProof),
                        "ArtistGuests" => validate!(ArtistGuests),
                        "Snapshot" => validate!(Snapshot),
                        "StudioSearch" => validate!(crate::http::directory::StudioSearch),
                        "StudioTitles" => validate!(crate::http::directory::StudioTitles),
                        "Genres" => validate!(crate::http::directory::Genres),
                        "GenreTitles" => validate!(crate::http::directory::GenreTitles),
                        "LibrarySeeds" => validate!(crate::http::recommendations::LibrarySeeds),
                        "Recommendations" => {
                            validate!(crate::http::recommendations::Recommendations)
                        }
                        "ConnectionGraph" => validate!(crate::http::browse::graph::Graph),
                        "array" if id == "animeTitles" => validate!(Vec<AnimeTitle>),
                        "array" if id == "recordingMatches" => validate!(Vec<RecordingMatch>),
                        "array" if id == "search" => validate!(Vec<Hit>),
                        "array" if id == "catalogBatch" => validate!(Vec<BatchStatus>),
                        other => panic!("unverified example {id} {other}"),
                    }
                    .unwrap_or_else(|e| panic!("{id} {name}: {e}"));
                };
                if !op["requestBody"].is_null() {
                    let media = &op["requestBody"]["content"]["application/json"];
                    assert_eq!(op["requestBody"]["required"], true, "{id}");
                    if id == "discover" {
                        for tag in ["TV", "Anime", "Music"] {
                            assert!(op["tags"].as_array().unwrap().iter().any(|t| t == tag));
                        }
                    }
                    for body in examples(media) {
                        check(&media["schema"], body);
                    }
                }
                let responses = op["responses"].as_object().unwrap();
                assert!(!responses.contains_key("422"), "{id}");
                for (status, res) in responses {
                    assert!(
                        !res["description"].as_str().unwrap().is_empty(),
                        "{id} {status}"
                    );
                    let media = &res["content"]["application/json"];
                    // The public documents set their own caching, undeclared here.
                    if path.starts_with("/v1/") && !path.starts_with("/v1/documents/") {
                        assert_eq!(res["headers"]["Cache-Control"]["required"], true, "{id}");
                        if !media.is_null() {
                            for body in examples(media) {
                                check(&media["schema"], body);
                            }
                        }
                    }
                    assert_eq!(res["headers"]["X-Request-Id"]["required"], true, "{id}");
                    if status == "202" {
                        assert_eq!(
                            media["schema"]["$ref"],
                            if id == "ensureMovie" {
                                "#/components/schemas/Receipt"
                            } else {
                                "#/components/schemas/PendingDecision"
                            }
                        );
                        for name in ["Retry-After", "Location"] {
                            assert_eq!(res["headers"][name]["required"], true, "{id}");
                        }
                        assert_eq!(res["headers"]["Retry-After"]["schema"]["type"], "integer");
                        assert_eq!(
                            res["headers"]["Location"]["example"]
                                .as_str()
                                .unwrap()
                                .split('/')
                                .nth(2),
                            Some(if id == "submitLookup" {
                                "lookups"
                            } else {
                                "requests"
                            })
                        );
                    }
                    if matches!(status.as_str(), "200" | "304")
                        && matches!(id, "getMovie" | "catalogDetail")
                    {
                        assert_eq!(res["headers"]["ETag"]["required"], true);
                        assert_eq!(res["headers"]["X-Heya-Freshness"]["required"], true);
                    }
                    if matches!(status.as_str(), "304" | "308") {
                        assert!(res.get("content").is_none(), "{id} {status}");
                    }
                }
            }
        }
    }
}
