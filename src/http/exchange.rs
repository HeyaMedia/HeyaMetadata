//! Many questions of one installation in one request. A media server that
//! matches a library asks for thousands of items, and one trip for each of
//! them costs both sides more than the answers do.
use super::{
    ApiError, Problem, catalog, flows as lookups,
    shared::{self, Reader},
};
use crate::catalog::{
    access::{self, Detail},
    documents::{self, Place},
    editions, enrichment,
    flows::{self, Submission},
    lookup, translations,
};
use aide::OperationInput;
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Extension, Json,
    extract::{ConnectInfo, FromRequestParts, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, TryStreamExt, stream};
use heya_metadata_api::{
    Document, DocumentAddress, EditionsSearch, Exchange, ExchangeLookup, ExchangePage,
    ExchangeRecord, LookupAnswer, LookupResult, LookupState, RecordAnswer, Search, SearchAnswer,
};
use riverqueue::Client;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

/// Questions of one request that are worked on at the same time.
const AT_ONCE: usize = 8;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/exchange",
        post_with(exchange, |op| {
            shared::optional("Requests", op)
                .id("exchange")
                .summary("Ask many things at once")
                .description("Submit lookups, recover receipts, search saved records, find the documents that hold records and compare the editions of albums. Every answer has the status it would have had by itself. Prefer this over single requests for unattended work. Lookups, receipts and store_searches need an installation token, the rest is open to everybody.")
                .response::<200, Json<ExchangePage>>()
                .response::<429, Json<Problem>>()
        }),
    )
    .api_route(
        "/v1/documents/{language}/{id}",
        get_with(current, |op| {
            op.id("currentDocument")
                .tag("Catalog")
                .summary("Find the current document of a record")
                .description("A fixed address for every public ID, which is the MusicBrainz ID for music. It leads to the current version of the document that holds the record. No token is needed.")
                .response::<307, ()>()
                .response::<404, Json<Problem>>()
        }),
    )
    .api_route(
        "/v1/documents/{language}/{id}/{version}",
        get_with(document, |op| {
            op.id("document")
                .tag("Catalog")
                .summary("Read a complete document")
                .description("An artist with all albums, editions and songs, or a series with all seasons and episodes. POST /v1/exchange gives the address. An address always holds the same document and needs no token, so keep it as long as you like. A 307 leads to the current version of one that changed meanwhile. The document of a very large artist holds only the artist, and each album has its own.")
                .response::<200, Json<Document>>()
                .response::<307, ()>()
                .response::<404, Json<Problem>>()
        }),
    )
}

async fn exchange(
    reader: Reader,
    State(pool): State<PgPool>,
    Extension(jobs): Extension<Client>,
    Json(input): Json<Exchange>,
) -> Result<Response, ApiError> {
    let asked = input.lookups.len()
        + input.receipts.len()
        + input.searches.len()
        + input.records.len()
        + input.editions.len()
        + input.store_searches.len();
    if asked == 0
        || input.lookups.len() > 64
        || input.receipts.len() > 64
        || input.searches.len() > 32
        || input.records.len() > 64
        || input.editions.len() > 50
        || input.store_searches.len() > 50
    {
        return Err(catalog::invalid());
    }
    // What belongs to one installation needs to know which it is.
    if !(input.lookups.is_empty() && input.receipts.is_empty() && input.store_searches.is_empty()) {
        reader.installation()?;
    }
    let actor = reader.actor;
    let languages: Vec<String> = input
        .lookups
        .iter()
        .map(|ask| ask.lookup.evidence.language.clone().unwrap_or_default())
        .collect();
    let queued = !input.lookups.is_empty();
    let started = std::time::Instant::now();
    let counts = [
        input.lookups.len(),
        input.receipts.len(),
        input.searches.len(),
        input.records.len(),
    ];
    let conditional = input.records.iter().filter(|r| r.etag.is_some()).count();
    let saved = input.records.iter().filter(|r| r.saved).count();
    let albums = input.editions.len();
    let sought = input.store_searches.len();
    let (lookups, receipts, searches, records, found_editions, store_searches) = tokio::join!(
        stream::iter(input.lookups)
            .map(|ask| submit(&pool, &jobs, actor, ask))
            .buffered(AT_ONCE)
            .collect::<Vec<_>>(),
        stream::iter(input.receipts)
            .map(|id| receipt(&pool, actor, id))
            .buffered(AT_ONCE)
            .collect::<Vec<_>>(),
        stream::iter(input.searches)
            .map(|query| search(&pool, &jobs, &reader, query))
            .buffered(AT_ONCE)
            .collect::<Vec<_>>(),
        records(&pool, &jobs, &reader, &input.records),
        editions::exchange(&pool, &input.editions),
        stream::iter(input.store_searches)
            .map(|id| editions::search(&pool, &jobs, id))
            .buffered(AT_ONCE)
            .try_collect::<Vec<_>>(),
    );
    let mut page = ExchangePage {
        lookups,
        receipts,
        searches,
        records: records?,
        editions: found_editions.map_err(ApiError::unavailable)?,
        store_searches: store_searches
            .map_err(ApiError::unavailable)?
            .into_iter()
            .map(|state| EditionsSearch { state })
            .collect(),
    };
    // Say at once where the records that were found can be read. A receipt
    // that is done changed its record.
    let named = page
        .lookups
        .iter_mut()
        .zip(languages.iter().map(String::as_str))
        .map(|(answer, language)| (answer, language, false))
        .chain(page.receipts.iter_mut().map(|answer| (answer, "", true)));
    let mut wanted: BTreeMap<_, Vec<(Uuid, &mut LookupAnswer)>> = BTreeMap::new();
    for (answer, language, changed) in named {
        let lang = lookup::read_locale(Some(language).filter(|l| !l.is_empty()));
        if let (Some(id), Some(lang)) = (answer.result.as_ref().and_then(|r| r.entity_id), lang) {
            wanted
                .entry((lang, changed))
                .or_default()
                .push((id, answer));
        }
    }
    for ((lang, changed), answers) in wanted {
        let ids: Vec<Uuid> = answers.iter().map(|(id, _)| *id).collect();
        let places = documents::places(&pool, &ids, lang, |_| {
            if changed {
                documents::SETTLES
            } else {
                Duration::MAX
            }
        })
        .await
        .map_err(ApiError::unavailable)?;
        for (id, answer) in answers {
            if let Some(place) = places.get(&id) {
                enrichment::on_read_item(&pool, place.item);
                answer.document = place.address.clone();
            }
        }
    }
    tracing::info!(
        lookups = counts[0],
        receipts = counts[1],
        searches = counts[2],
        records = counts[3],
        conditional,
        saved,
        albums,
        sought,
        references = page
            .records
            .iter()
            .filter(|r| r.reference.is_some())
            .count(),
        missing = page.records.iter().filter(|r| r.status == 404).count(),
        duration_ms = started.elapsed().as_millis() as u64,
        "exchange"
    );
    if !queued {
        return Ok(Json(page).into_response());
    }
    let room = crate::limits::queue(&pool, actor).await;
    Ok(lookups::with_queue(room, Ok(Json(page).into_response())))
}

fn failed(error: &ApiError) -> (u16, Option<String>) {
    let (status, code) = error.parts();
    (status.as_u16(), Some(code.to_owned()))
}

fn result(result: LookupResult) -> LookupAnswer {
    LookupAnswer {
        status: if matches!(result.state, LookupState::Pending) {
            202
        } else {
            200
        },
        code: None,
        result: Some(result),
        document: None,
    }
}

async fn submit(pool: &PgPool, jobs: &Client, actor: Uuid, ask: ExchangeLookup) -> LookupAnswer {
    let refused = |status, code: &str| LookupAnswer {
        status,
        code: Some(code.to_owned()),
        result: None,
        document: None,
    };
    match flows::submit(pool, jobs, actor, ask.lookup, !ask.known_only).await {
        Ok(Submission::Result(found)) => result(found),
        Ok(Submission::Invalid) => refused(400, "invalid_parameters"),
        Ok(Submission::Conflict) => refused(409, "idempotency_conflict"),
        Ok(Submission::NeedsPlace) => refused(204, "needs_place"),
        Ok(Submission::Full) => refused(429, "queue_full"),
        Ok(Submission::Paused) => refused(503, "provider_paused"),
        Ok(Submission::Expired) => refused(404, "candidate_not_found"),
        Err(error) => {
            let (status, code) = failed(&ApiError::unavailable(error));
            LookupAnswer {
                status,
                code,
                result: None,
                document: None,
            }
        }
    }
}

async fn receipt(pool: &PgPool, actor: Uuid, id: Uuid) -> LookupAnswer {
    match flows::status(pool, actor, id).await {
        Ok(Some(found)) => LookupAnswer {
            status: 200,
            ..result(found)
        },
        Ok(None) => LookupAnswer {
            status: 404,
            code: Some("request_not_found".into()),
            result: None,
            document: None,
        },
        Err(error) => {
            let (status, code) = failed(&ApiError::unavailable(error));
            LookupAnswer {
                status,
                code,
                result: None,
                document: None,
            }
        }
    }
}

async fn search(pool: &PgPool, jobs: &Client, reader: &Reader, query: Search) -> SearchAnswer {
    // One that waits for providers would hold up all the others.
    let answer = if query.saved == Some(true) || query.exact == Some(true) {
        catalog::find(pool, jobs, reader, &query).await
    } else {
        Err(catalog::invalid())
    };
    match answer {
        Ok((_, hits)) => SearchAnswer {
            status: 200,
            code: None,
            hits,
        },
        Err(error) => {
            let (status, code) = failed(&error);
            SearchAnswer {
                status,
                code,
                hits: Vec::new(),
            }
        }
    }
}

/// Say where each record is. What is known is answered at once, the others one
/// by one.
async fn records(
    pool: &PgPool,
    jobs: &Client,
    reader: &Reader,
    asks: &[ExchangeRecord],
) -> Result<Vec<RecordAnswer>, ApiError> {
    let mut answers = vec![RecordAnswer::default(); asks.len()];
    let mut groups: BTreeMap<&'static str, Vec<usize>> = BTreeMap::new();
    for (at, ask) in asks.iter().enumerate() {
        match lookup::read_locale(ask.language.as_deref()).filter(|_| !ask.id.is_nil()) {
            Some(lang) => groups.entry(lang).or_default().push(at),
            None => {
                answers[at].status = 400;
                answers[at].code = Some("invalid_parameters".into());
            }
        }
    }
    for (lang, at) in groups {
        let ids: Vec<Uuid> = at.iter().map(|at| asks[*at].id).collect();
        // Whoever holds an edition asks because it may have changed.
        let held: HashSet<Uuid> = at
            .iter()
            .filter(|at| asks[**at].etag.is_some())
            .map(|at| asks[*at].id)
            .collect();
        let places = documents::places(pool, &ids, lang, |id| {
            if held.contains(&id) {
                Duration::ZERO
            } else {
                Duration::MAX
            }
        })
        .await
        .map_err(ApiError::unavailable)?;
        let open: Vec<Uuid> = at
            .iter()
            .filter(|at| !asks[**at].saved)
            .map(|at| asks[*at].id)
            .collect();
        translations::request_later(pool, &open, lang);
        let mut others = Vec::new();
        for at in at {
            match places.get(&asks[at].id).filter(|place| place.published) {
                Some(place) => {
                    enrichment::on_read_item(pool, place.item);
                    answers[at] = placed(place, &asks[at]);
                }
                None => others.push(at),
            }
        }
        // Merged and retired IDs, and records that are only a name so far.
        let read: Vec<_> = stream::iter(others)
            .map(|at| async move { (at, single(pool, jobs, reader, &asks[at], lang).await) })
            .buffered(AT_ONCE)
            .collect()
            .await;
        for (at, answer) in read {
            answers[at] = answer.unwrap_or_else(|error| {
                let (status, code) = failed(&error);
                RecordAnswer {
                    status,
                    code,
                    ..Default::default()
                }
            });
        }
    }
    Ok(answers)
}

fn placed(place: &Place, ask: &ExchangeRecord) -> RecordAnswer {
    // A tag ends in the revision.
    let same = ask.etag.as_deref().is_some_and(|tag| {
        tag.trim_matches('"')
            .rsplit('-')
            .next()
            .is_some_and(|revision| revision == place.revision.to_string())
    });
    match &place.address {
        _ if same => RecordAnswer {
            status: 304,
            etag: ask.etag.clone(),
            ..Default::default()
        },
        Some(document) => RecordAnswer {
            status: 200,
            document: Some(document.clone()),
            ..Default::default()
        },
        // It is in no document. Read it by itself.
        None => RecordAnswer {
            status: 413,
            code: Some("no_document".into()),
            ..Default::default()
        },
    }
}

async fn single(
    pool: &PgPool,
    jobs: &Client,
    reader: &Reader,
    ask: &ExchangeRecord,
    lang: &str,
) -> Result<RecordAnswer, ApiError> {
    let answer = |status, code: Option<&str>, target| RecordAnswer {
        status,
        code: code.map(str::to_owned),
        target,
        ..Default::default()
    };
    if ask.saved {
        // Links are read under the successor of a merged record.
        let found = access::find(pool, ask.id, true)
            .await
            .map_err(ApiError::unavailable)?;
        let Some(item) = found else {
            return Ok(answer(404, Some("not_cached"), None));
        };
        let read = catalog::bundle(pool, &item, lang).await?;
        // A large one is read page by page.
        return Ok(match read {
            Some(bundle) if !item.published && bundle.links.len() <= 500 => RecordAnswer {
                status: 200,
                etag: Some(bundle.etag.clone()),
                reference: Some(Box::new(bundle)),
                ..Default::default()
            },
            Some(_) => answer(413, Some("no_document"), None),
            None => answer(404, Some("not_cached"), None),
        });
    }
    if !catalog::may_read(pool, reader, ask.id).await? {
        return Ok(answer(404, Some("not_cached"), None));
    }
    let detail = access::detail(pool, jobs, reader.actor, ask.id, lang)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(match detail {
        Detail::Saved(_) => answer(413, Some("no_document"), None),
        Detail::Retired(Some(id)) => answer(308, None, Some(id)),
        Detail::Retired(None) => answer(410, Some("retired"), None),
        Detail::Unknown => answer(404, Some("not_cached"), None),
        Detail::Lookup(decision) => match (decision.state.as_str(), decision.request_id) {
            ("pending", Some(id)) => answer(202, None, Some(id)),
            ("pending", None) => answer(404, Some("not_cached"), None),
            ("full", _) => answer(429, Some("queue_full"), None),
            ("paused", _) => answer(503, Some("provider_paused"), None),
            _ => answer(409, Some("operator_retry_required"), None),
        },
    })
}

#[derive(Deserialize, JsonSchema)]
struct DocumentPath {
    language: String,
    id: Uuid,
    version: String,
}

/// The address that the connection comes from.
struct Peer(Option<IpAddr>);
impl OperationInput for Peer {}
impl<S: Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        Ok(Self(peer.map(|peer| peer.0.ip())))
    }
}

/// Documents that callers without a token have in the making at once. The
/// rest of the places stay free for media servers, which have one.
static STRANGERS: Semaphore = Semaphore::const_new(8);

/// A caller that is neither the operator nor a client with a token.
async fn stranger(pool: &PgPool, headers: &HeaderMap) -> Result<bool, ApiError> {
    if crate::http::browse::operator() {
        return Ok(false);
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"));
    // Anybody can make up an identity.
    let Some((_, token)) = token.filter(|(_, token)| !crate::clients::own_identity(token)) else {
        return Ok(true);
    };
    Ok(crate::clients::identify(pool, token)
        .await
        .map_err(ApiError::unavailable)?
        .is_none())
}

/// One of the strangers' turns to have something made. None after a wait that
/// is too long: they queue up behind each other.
async fn turn() -> Result<Option<SemaphorePermit<'static>>, ApiError> {
    match tokio::time::timeout(Duration::from_secs(5), STRANGERS.acquire()).await {
        Ok(turn) => turn.map(Some).map_err(ApiError::unavailable),
        Err(_) => Ok(None),
    }
}

fn too_many_documents() -> Response {
    let mut response = crate::http::too_many_requests().into_response();
    *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    response
}

/// To the current version. Caches ask again after a minute.
fn redirect(address: &DocumentAddress) -> Response {
    (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, documents::path(address)),
            (header::CACHE_CONTROL, "public, max-age=60".to_owned()),
        ],
    )
        .into_response()
}

#[derive(Deserialize, JsonSchema)]
struct CurrentPath {
    language: String,
    id: Uuid,
}

/// The fixed address of a record: it leads to the document that holds it now.
async fn current(
    State(pool): State<PgPool>,
    Path(path): Path<CurrentPath>,
    Peer(peer): Peer,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let lang = lookup::read_locale(Some(&path.language)).ok_or_else(catalog::invalid)?;
    // What a record's document holds may have to be worked out first. A
    // stranger takes a turn for that, and it counts as a making when the
    // document is not there either. Its making at the address that this leads
    // to counts once more.
    let asks = !documents::planned(path.id).await && stranger(&pool, &headers).await?;
    let _turn = if asks {
        let Some(turn) = turn().await? else {
            return Ok(too_many_documents());
        };
        Some(turn)
    } else {
        None
    };
    let places = documents::places(&pool, &[path.id], lang, |_| Duration::from_secs(60))
        .await
        .map_err(ApiError::unavailable)?;
    let address = places
        .get(&path.id)
        .and_then(|place| place.address.as_ref())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?;
    if asks
        && !documents::made(address).await
        && !crate::http::browse::stranger_may_make(&headers, peer)
    {
        return Ok(too_many_documents());
    }
    Ok(redirect(address))
}

/// The same bytes for everybody, so it needs no token and any cache may keep
/// it. The address of a new document only becomes known through an exchange.
async fn document(
    State(pool): State<PgPool>,
    Path(path): Path<DocumentPath>,
    Peer(peer): Peer,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let version = path.version.len() == 24
        && path
            .version
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !version || lookup::read_locale(Some(&path.language)) != Some(path.language.as_str()) {
        return Err(missing());
    }
    let address = DocumentAddress {
        id: path.id,
        language: path.language,
        version: path.version,
    };
    // A document that exists is never held back, only the making of one.
    let asks = !documents::made(&address).await && stranger(&pool, &headers).await?;
    if asks && !crate::http::browse::stranger_may_make(&headers, peer) {
        return Ok(too_many_documents());
    }
    let _turn = if asks {
        let Some(turn) = turn().await? else {
            return Ok(too_many_documents());
        };
        Some(turn)
    } else {
        None
    };
    let Some(body) = documents::open(&pool, &address)
        .await
        .map_err(ApiError::unavailable)?
    else {
        // It changed since the caller was told of it.
        let next = documents::moved(&pool, &address)
            .await
            .map_err(ApiError::unavailable)?
            .ok_or_else(missing)?;
        return Ok(redirect(&next));
    };
    let zipped = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("gzip"));
    let mut response = if zipped {
        ([(header::CONTENT_ENCODING, "gzip")], body).into_response()
    } else {
        let plain = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&*body), &mut out)
                .map(|_| out)
        })
        .await
        .map_err(ApiError::unavailable)?
        .map_err(ApiError::unavailable)?;
        plain.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    Ok(response)
}
