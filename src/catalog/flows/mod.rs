//! Installation-private requests. The shared provider generation can be
//! replaced after expiry without losing this request or reopening its outcome.
mod extra;
mod feed;
use super::{
    Tx,
    candidates::{self, Choice},
    lookup,
    model::Claims,
};
use crate::movies::{self, Admission, SourceKey};
use anyhow::{Context, Result};
pub use extra::dispatch;
pub use feed::{cleanup, page};
use heya_metadata_api::{Lookup, LookupResult, LookupState as State};
use riverqueue::Client;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

pub enum Submission {
    Result(LookupResult),
    Invalid,
    Conflict,
    Full,
    Paused,
    Expired,
    /// The caller has no queue place, and this needs a new provider request.
    /// Nothing was recorded.
    NeedsPlace,
}

fn pending(id: Uuid) -> LookupResult {
    LookupResult {
        request_id: id,
        state: State::Pending,
        entity_id: None,
        candidates: vec![],
        error_code: None,
    }
}
pub async fn status(pool: &PgPool, actor: Uuid, id: Uuid) -> Result<Option<LookupResult>> {
    let row: Option<Option<Json<LookupResult>>> =
        sqlx::query_scalar("SELECT outcome FROM lookup_request WHERE id=$1 AND client_id=$2")
            .bind(id)
            .bind(actor)
            .fetch_optional(pool)
            .await?;
    crate::archive::catalog::drain(pool).await?;
    Ok(row.map(|o| o.map_or_else(|| pending(id), |o| o.0)))
}

#[derive(sqlx::FromRow)]
struct Request {
    id: Uuid,
    client_id: Uuid,
    language: String,
    ids: Json<Claims>,
    sections: Vec<String>,
}

fn valid(input: &Lookup) -> bool {
    let d = &input.evidence;
    !input.key.is_nil()
        && lookup::locale(d.language.as_deref()).is_some()
        && lookup::valid_evidence(d)
        && input
            .sections
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == input.sections.len()
        && input
            .sections
            .iter()
            .all(|s| lookup::valid_section(&d.kind, s))
        && !(input.candidate.is_some() && input.entity_id.is_some())
        && input
            .candidate
            .or(input.entity_id)
            .is_none_or(|id| !id.is_nil() && d.ids.is_empty() && d.query.is_none())
}

pub async fn submit(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    input: Lookup,
    queue: bool,
) -> Result<Submission> {
    if !valid(&input) {
        return Ok(Submission::Invalid);
    }
    admit(pool, jobs, actor, input, None, queue).await
}

pub async fn fingerprint(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    request: heya_metadata_api::FingerprintLookup,
) -> Result<Submission> {
    let Some(source) = super::fingerprint::source(actor, &request.input) else {
        return Ok(Submission::Invalid);
    };
    if request.key.is_nil() {
        return Ok(Submission::Invalid);
    }
    let input = Lookup {
        key: request.key,
        evidence: lookup::Discovery {
            kind: "recording".into(),
            ..Default::default()
        },
        sections: Vec::new(),
        candidate: None,
        entity_id: None,
    };
    admit(
        pool,
        jobs,
        actor,
        input,
        Some((source, request.input)),
        true,
    )
    .await
}

const INTENT_SEED: i64 = 27090346;

async fn admit(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    input: Lookup,
    acoustic: Option<(SourceKey, super::fingerprint::Input)>,
    queue: bool,
) -> Result<Submission> {
    let mut d = input.evidence.clone();
    let mut lang = lookup::locale(d.language.as_deref()).unwrap().to_string();
    let digest = match &acoustic {
        Some((source, _)) => Sha256::digest(format!("fingerprint:{}", source.external)).to_vec(),
        None => Sha256::digest(serde_json::to_vec(&input)?).to_vec(),
    };
    // Snapshot I/O and ranking must finish before taking the admission lock.
    // The normal planner still verifies every supplied identifier.
    if let Some(mbid) = d.ids.get("musicbrainz") {
        super::access::prepare_music(pool, actor, input.key, &d.kind, mbid).await?;
    }
    let local = lookup::local_hits(pool, &d, &lang).await?;
    let mut tx = pool.begin().await?;
    // One intent is admitted once. The admission lock that direct provider
    // requests share is taken by `reserve`, and only when a source is needed:
    // most lookups are answered here and must not queue behind each other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text||$2::text,$3))")
        .bind(actor)
        .bind(input.key)
        .bind(INTENT_SEED)
        .execute(&mut *tx)
        .await?;
    let previous: Option<(Uuid, Vec<u8>, Option<Json<LookupResult>>)> = sqlx::query_as(
        "SELECT id,digest,outcome FROM lookup_request WHERE client_id=$1 AND intent=$2",
    )
    .bind(actor)
    .bind(input.key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((id, old, outcome)) = previous {
        return Ok(if old != digest {
            Submission::Conflict
        } else {
            Submission::Result(outcome.map_or_else(|| pending(id), |o| o.0))
        });
    }
    if let Some(token) = input.candidate {
        let Some((choice, language)) = candidates::choice(&mut *tx, actor, token).await? else {
            return Ok(Submission::Expired);
        };
        if choice.kind != d.kind {
            return Ok(Submission::Invalid);
        }
        d.ids = choice.ids;
        lang = language;
    }
    let mut outcome = pending(Uuid::new_v4());
    let next = if let Some((source, _)) = &acoustic {
        lookup::Plan::Fetch(source.clone())
    } else if let Some(id) = input.entity_id {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM entity e
             JOIN projection p ON e.id=p.entity_id WHERE e.id=$1 AND e.kind=$2 AND NOT e.retired)",
        )
        .bind(id)
        .bind(&d.kind)
        .fetch_one(&mut *tx)
        .await?;
        if found {
            lookup::Plan::Ready(id)
        } else if let Some((kind, ids, key)) = super::found::detail(&mut *tx, id, &lang).await?
            && kind == d.kind
        {
            // A light search result. Fetch the full record now.
            d.ids = ids;
            lookup::Plan::Fetch(key)
        } else {
            return Ok(Submission::Expired);
        }
    } else {
        lookup::plan(&mut tx, &d, &lang, local).await?
    };
    let mut generation = None;
    match next {
        lookup::Plan::Ready(id) => {
            outcome.state = State::Ready;
            outcome.entity_id = Some(id);
        }
        lookup::Plan::Select(hits) => {
            outcome.state = State::NeedsSelection;
            outcome.candidates = hits;
        }
        lookup::Plan::NoMatch => outcome.state = State::NoMatch,
        lookup::Plan::Invalid => return Ok(Submission::Invalid),
        lookup::Plan::Fetch(key) => {
            let fingerprint = acoustic.as_ref().map(|(_, input)| input);
            // Without a place, what is already asked for may be joined. A
            // new request is undone with the transaction.
            let asked: Option<Uuid> = if queue {
                None
            } else {
                sqlx::query_scalar(
                    "SELECT generation FROM source_record
                     WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
                )
                .bind(&key.provider)
                .bind(&key.kind)
                .bind(&key.external)
                .bind(&key.language)
                .fetch_optional(&mut *tx)
                .await?
            };
            let admission = movies::reserve_lookup(&mut tx, jobs, actor, &key, fingerprint).await?;
            match admission {
                Admission::Pending(r) if !queue && asked != Some(r.request_id) => {
                    return Ok(Submission::NeedsPlace);
                }
                Admission::Full if !queue => return Ok(Submission::NeedsPlace),
                Admission::Full => return Ok(Submission::Full),
                Admission::Paused => return Ok(Submission::Paused),
                Admission::Pending(r) => generation = Some(r.request_id),
                Admission::Missing => outcome.state = State::NoMatch,
                Admission::Fresh | Admission::Failed | Admission::NotFailed => {
                    generation = Some(
                        sqlx::query_scalar(
                            "SELECT generation FROM source_record
                        WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
                        )
                        .bind(&key.provider)
                        .bind(&key.kind)
                        .bind(&key.external)
                        .bind(&key.language)
                        .fetch_one(&mut *tx)
                        .await?,
                    );
                }
            }
        }
    }
    let request = sqlx::query_as::<_, Request>(
        "INSERT INTO lookup_request
        (id,client_id,intent,digest,kind,language,ids,sections,generation)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id,client_id,language,ids,sections",
    )
    .bind(outcome.request_id)
    .bind(actor)
    .bind(input.key)
    .bind(digest)
    .bind(&d.kind)
    .bind(&lang)
    .bind(Json(&d.ids))
    .bind(&input.sections)
    .bind(generation)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(g) = generation
        && let Some(source) = terminal(&mut tx, g).await?
    {
        outcome = resolve(&mut tx, &request, g, &source).await?;
    }
    if !matches!(outcome.state, State::Pending) {
        finish(&mut tx, request, &outcome, false).await?;
    }
    tx.commit().await?;
    Ok(Submission::Result(outcome))
}

#[derive(sqlx::FromRow)]
struct Source {
    state: String,
    error_code: Option<String>,
    entity_id: Option<Uuid>,
    choices: Option<Json<Vec<Choice>>>,
}

// A finished search that leads to another request is not an outcome yet.
// Its lookups stay pending until the dispatcher moves them.
async fn terminal(tx: &mut Tx<'_>, generation: Uuid) -> Result<Option<Source>> {
    let source: Option<Source> = sqlx::query_as(
        "SELECT state,error_code,entity_id,
        -- A store is a fallback. One whose answer is unusable found nothing,
        -- and the next one decides.
        CASE WHEN NOT starts_with(kind,'search_') THEN NULL
             WHEN state='ready' THEN document
             WHEN provider='deezer' AND error_code='invalid_response' THEN '[]'::jsonb
        END AS choices
        FROM source_record WHERE generation=$1 AND state NOT IN ('queued','running')",
    )
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    let mut source: Option<Source> = source;
    if let Some(Json(choices)) = source.as_mut().and_then(|s| s.choices.as_mut()) {
        crate::musicbrainz::hydrate(choices).await?;
    }
    if let Some(choices) = source.as_ref().and_then(|s| s.choices.as_deref())
        && following(tx, generation, choices).await?.is_some()
    {
        return Ok(None);
    }
    Ok(source)
}

async fn following(
    tx: &mut Tx<'_>,
    generation: Uuid,
    choices: &[Choice],
) -> Result<Option<SourceKey>> {
    let key: SourceKey = sqlx::query_as(
        "SELECT provider,kind,external,language FROM source_record WHERE generation=$1",
    )
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    super::store_search::follow(tx, &key, choices).await
}

/// Move lookups from a finished search to the request that follows it. This
/// runs outside publication, which must not take the admission lock.
pub async fn advance(pool: &PgPool, jobs: &Client) -> Result<()> {
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT r.id FROM lookup_request r JOIN source_record s ON s.generation=r.generation
         WHERE r.outcome IS NULL AND s.kind=ANY($1) AND (s.state='ready'
           OR s.state='failed' AND s.provider='deezer' AND s.error_code='invalid_response')
         ORDER BY r.created_at,r.id LIMIT 16",
    )
    .bind(super::store_search::KINDS.as_slice())
    .fetch_all(pool)
    .await?;
    for id in waiting {
        let mut tx = pool.begin().await?;
        let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(27090341)")
            .fetch_one(&mut *tx)
            .await?;
        if !available {
            break;
        }
        let Some(request) = sqlx::query_as::<_, Request>(
            "SELECT id,client_id,language,ids,sections FROM lookup_request
             WHERE id=$1 AND outcome IS NULL FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            continue;
        };
        let Some((mut generation, Json(mut choices))) =
            sqlx::query_as::<_, (Uuid, Json<Vec<Choice>>)>(
                "SELECT s.generation,
               CASE WHEN s.state='ready' THEN s.document ELSE '[]'::jsonb END
             FROM lookup_request r JOIN source_record s ON s.generation=r.generation
             WHERE r.id=$1 AND (s.state='ready'
               OR s.state='failed' AND s.provider='deezer' AND s.error_code='invalid_response')",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
        else {
            continue;
        };
        crate::musicbrainz::hydrate(&mut choices).await?;
        let mut outcome = None;
        if let Some(key) = following(&mut tx, generation, &choices).await? {
            match movies::reserve_lookup(&mut tx, jobs, request.client_id, &key, None).await? {
                Admission::Pending(r) => generation = r.request_id,
                // Try again on a later tick.
                Admission::Full => continue,
                // A pause is not a miss. Let the caller ask again.
                Admission::Paused => {
                    outcome = Some(LookupResult {
                        state: State::Failed,
                        error_code: Some("service_unavailable".into()),
                        ..pending(id)
                    });
                }
                Admission::Missing => {
                    outcome = Some(LookupResult {
                        state: State::NoMatch,
                        ..pending(id)
                    });
                }
                Admission::Fresh | Admission::Failed | Admission::NotFailed => {
                    generation = sqlx::query_scalar(
                        "SELECT generation FROM source_record
                         WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
                    )
                    .bind(&key.provider)
                    .bind(&key.kind)
                    .bind(&key.external)
                    .bind(&key.language)
                    .fetch_one(&mut *tx)
                    .await?;
                }
            }
        }
        if outcome.is_none() {
            sqlx::query("UPDATE lookup_request SET generation=$2 WHERE id=$1")
                .bind(id)
                .bind(generation)
                .execute(&mut *tx)
                .await?;
            if let Some(source) = terminal(&mut tx, generation).await? {
                outcome = Some(resolve(&mut tx, &request, generation, &source).await?);
            }
        }
        if let Some(outcome) = outcome {
            finish(&mut tx, request, &outcome, true).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn resolve(
    tx: &mut Tx<'_>,
    req: &Request,
    generation: Uuid,
    source: &Source,
) -> Result<LookupResult> {
    let mut result = pending(req.id);
    result.state = match source.state.as_str() {
        "missing" => State::NoMatch,
        "ready" if source.choices.is_some() => {
            let choices = source.choices.as_deref().unwrap();
            if choices.is_empty() {
                State::NoMatch
            } else {
                result.candidates =
                    candidates::tokens(tx, req.client_id, generation, choices.clone()).await?;
                State::NeedsSelection
            }
        }
        "ready" => {
            let id = source.entity_id.context("missing provider identity")?;
            let matched: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM projection p JOIN entity e ON p.entity_id=e.id
                WHERE e.id=$1 AND NOT e.retired AND (
                    NOT EXISTS (SELECT FROM jsonb_each_text($2::jsonb) i WHERE NOT EXISTS (
                        SELECT FROM claim c WHERE c.entity_id=e.id AND c.scheme=i.key AND c.value=i.value))
                    OR (
                        e.kind='recording'
                        AND EXISTS (SELECT FROM claim c WHERE c.entity_id=e.id AND c.scheme='musicbrainz')
                        AND NOT EXISTS (SELECT FROM jsonb_each_text($2::jsonb - 'musicbrainz') i
                            WHERE NOT EXISTS (SELECT FROM claim c
                                WHERE c.entity_id=e.id AND c.scheme=i.key AND c.value=i.value))
                        AND EXISTS (SELECT FROM source_record s WHERE s.generation=$3
                            AND s.entity_id=e.id AND s.provider='musicbrainz' AND s.kind=e.kind
                            AND s.state='ready' AND s.external=$2->>'musicbrainz')
                        AND NOT EXISTS (SELECT FROM claim c JOIN projection other ON other.entity_id=c.entity_id
                            WHERE c.kind=e.kind AND c.scheme='musicbrainz' AND c.value=$2->>'musicbrainz'
                              AND c.entity_id<>e.id)
                    )))",
            )
            .bind(id)
            .bind(&req.ids)
            .bind(generation)
            .fetch_one(&mut **tx)
            .await?;
            if matched {
                result.entity_id = Some(id);
                State::Ready
            } else {
                result.error_code = Some("identity_conflict".into());
                State::Failed
            }
        }
        _ => {
            result.error_code = source.error_code.clone();
            State::Failed
        }
    };
    Ok(result)
}

async fn finish(tx: &mut Tx<'_>, req: Request, outcome: &LookupResult, notify: bool) -> Result<()> {
    let seq = if notify {
        Some(feed::advance(tx, req.client_id).await?)
    } else {
        None
    };
    sqlx::query(
        "UPDATE lookup_request SET outcome=$2,seq=$3,finished_at=clock_timestamp(),generation=NULL
        WHERE id=$1 AND outcome IS NULL",
    )
    .bind(req.id)
    .bind(Json(outcome))
    .bind(seq)
    .execute(&mut **tx)
    .await?;
    if !notify && let Some(id) = outcome.entity_id {
        super::enrichment::plan(tx, id).await?;
    }
    if let Some(id) = outcome.entity_id
        && !req.sections.is_empty()
    {
        sqlx::query(
            "INSERT INTO lookup_extra(entity_id,language,section,client_id)
            SELECT $1,$2,section,$3 FROM unnest($4::text[]) section ORDER BY section
            ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(req.language)
        .bind(req.client_id)
        .bind(req.sections)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

// Called inside the same transaction that publishes the entity, commits a
// provider miss or parks a terminal failure. Lock clients in a stable order.
pub async fn settled(tx: &mut Tx<'_>, generation: Uuid) -> Result<()> {
    let Some(source) = terminal(tx, generation).await? else {
        return Ok(());
    };
    let waiting: Vec<Request> = sqlx::query_as(
        "SELECT id,client_id,language,ids,sections FROM lookup_request
        WHERE generation=$1 AND outcome IS NULL ORDER BY client_id,id FOR UPDATE",
    )
    .bind(generation)
    .fetch_all(&mut **tx)
    .await?;
    for req in waiting {
        let outcome = resolve(tx, &req, generation, &source).await?;
        finish(tx, req, &outcome, true).await?;
    }
    let published = source.entity_id.filter(|_| source.state == "ready");
    extra::settled(tx, generation, published).await?;
    if let Some(id) = published {
        super::enrichment::plan(tx, id).await?;
    }
    Ok(())
}
