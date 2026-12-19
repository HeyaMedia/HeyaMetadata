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
pub(super) use extra::{automatic, resolve_key};
pub use feed::{cleanup, page};
use heya_metadata_api::{Hit, Lookup, LookupResult, LookupState as State};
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
        && input.sections.iter().all(|s| extra::valid(&d.kind, s))
        && !(input.candidate.is_some() && input.entity_id.is_some())
        && input
            .candidate
            .or(input.entity_id)
            .is_none_or(|id| !id.is_nil() && d.ids.is_empty() && d.query.is_none())
}

fn search_key(input: &Lookup, lang: &str) -> Option<SourceKey> {
    let d = &input.evidence;
    let imdb = d.ids.get("imdb").filter(|s| {
        matches!(d.kind.as_str(), "movie" | "person" | "tv")
            && super::screen::valid_imdb(s, d.kind == "person")
    });
    let query = if let Some(imdb) = imdb {
        candidates::Query {
            query: imdb.clone(),
            year: None,
            imdb: true,
        }
    } else if d.upstream {
        candidates::Query {
            query: d.query.as_ref()?.trim().to_lowercase(),
            year: d.year,
            imdb: false,
        }
    } else {
        return None;
    };
    let provider = match d.kind.as_str() {
        "movie" | "tv" | "person" | "anime" => "tmdb",
        kind if super::music::endpoint(kind).is_some() => "musicbrainz",
        _ => return None,
    };
    Some(SourceKey::new(
        provider,
        &format!("search_{}", d.kind),
        &serde_json::to_string(&query).ok()?,
        lang,
    ))
}

pub async fn submit(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    input: Lookup,
) -> Result<Submission> {
    if !valid(&input) {
        return Ok(Submission::Invalid);
    }
    let d = &input.evidence;
    let mut lang = lookup::locale(d.language.as_deref()).unwrap().to_string();
    let digest = Sha256::digest(serde_json::to_vec(&input)?).to_vec();
    // Read-only ranking happens outside the short admission transaction.
    let mut local = Vec::new();
    if d.ids.is_empty()
        && let Some(q) = &d.query
    {
        local = lookup::search(pool, q, Some(&d.kind), &lang, d.year, 20, 0).await?;
        if let Some(h) = &d.hints {
            lookup::rank(h, pool, &mut local, &lang).await?;
        }
    }
    let mut tx = pool.begin().await?;
    // Use the same admission lock as direct provider requests, including on
    // instant responses. Never keep it while doing provider I/O.
    sqlx::query("SELECT pg_advisory_xact_lock(27090341)")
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
    let mut ids = d.ids.clone();
    if let Some(token) = input.candidate {
        let row:Option<(Json<Choice>,String)>=sqlx::query_as(
          "SELECT s.document->c.position,s.language FROM candidate c JOIN source_record s USING(generation)
           WHERE c.actor=$1 AND token=$2 AND expires>now() AND fresh_until>now() AND state='ready'")
          .bind(actor).bind(token).fetch_optional(&mut *tx).await?;
        let Some((Json(choice), language)) = row else {
            return Ok(Submission::Expired);
        };
        if choice.kind != d.kind {
            return Ok(Submission::Invalid);
        }
        ids = choice.ids;
        lang = language;
    }
    let mut outcome = pending(Uuid::new_v4());
    if let Some(id) = input.entity_id {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM entity e
             JOIN projection p ON e.id=p.entity_id WHERE e.id=$1 AND e.kind=$2 AND NOT e.retired)",
        )
        .bind(id)
        .bind(&d.kind)
        .fetch_one(&mut *tx)
        .await?;
        if !found {
            return Ok(Submission::Expired);
        }
        outcome.state = State::Ready;
        outcome.entity_id = Some(id);
    }
    if !ids.is_empty() {
        // All supplied claims must agree. A name, a partial claim or an
        // unresolved stub alone cannot satisfy a durable request.
        let known: Vec<(Uuid, bool, String, Option<String>, bool)> =
            if crate::archive::catalog_enabled() {
                let mut rows = Vec::new();
                for id in crate::catalog::resolve(&mut *tx, &d.kind, &ids).await? {
                    if let Some(item) = crate::catalog::read(pool, id, &lang).await? {
                        let matches = |k: &str, v: &String| item.record.ids.get(k) == Some(v);
                        let exact = ids.iter().all(|(k, v)| matches(k, v));
                        let attach = d.kind == "artist"
                            && ids.contains_key("musicbrainz")
                            && !item.record.ids.contains_key("musicbrainz")
                            && ids.iter().all(|(k, v)| k == "musicbrainz" || matches(k, v));
                        rows.push((id, exact, item.record.title, item.record.date, attach));
                    }
                }
                rows
            } else {
                sqlx::query_as(
            "SELECT DISTINCT ON (e.id) e.id, p.body->'ids' @> $2::jsonb,
                coalesce(CASE WHEN p.language<>$3 THEN catalog_text(p.localized,$3,'title')->>'value' END,p.body->>'title'),
                p.body->>'date',
                e.kind='artist' AND $2::jsonb ? 'musicbrainz' AND NOT ((p.body->'ids') ? 'musicbrainz')
                AND (p.body->'ids') @> ($2::jsonb - 'musicbrainz'::text)
             FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired JOIN projection p ON e.id=p.entity_id
             WHERE c.kind=$1 AND ($2::jsonb->>c.scheme)=c.value
             ORDER BY e.id,(p.language=$3) DESC,(p.language='und') DESC,(p.language='en-US') DESC,p.language")
            .bind(&d.kind).bind(Json(&ids)).bind(&lang).fetch_all(&mut *tx).await?
            };
        let retired: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM claim c JOIN entity e ON c.entity_id=e.id
            WHERE c.kind=$1 AND e.retired AND ($2::jsonb->>c.scheme)=c.value)",
        )
        .bind(&d.kind)
        .bind(Json(&ids))
        .fetch_one(&mut *tx)
        .await?;
        if retired {
            outcome.state = State::NoMatch;
        } else if let [(id, true, _, _, _)] = known.as_slice() {
            outcome.state = State::Ready;
            outcome.entity_id = Some(*id);
        } else if !known.is_empty() && !matches!(known.as_slice(), [(_, false, _, _, true)]) {
            // A single existing artist missing only the submitted MBID can
            // be checked independently. Never attach the supplied ID here.
            local = known
                .into_iter()
                .map(|(id, _, title, date, _)| Hit {
                    id: Some(id),
                    musicbrainz: None,
                    kind: d.kind.clone(),
                    title,
                    date,
                    candidate: None,
                })
                .collect();
        }
    }
    let mut generation = None;
    if !local.is_empty() {
        outcome.state = State::NeedsSelection;
        outcome.candidates = local;
    } else if matches!(outcome.state, State::Pending) {
        if let Some(key) =
            lookup::primary(&d.kind, &ids, &lang).or_else(|| search_key(&input, &lang))
        {
            let admission = movies::reserve(&mut tx, jobs, actor, &key, None, false, None).await?;
            match admission {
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
        } else if d.query.is_some() && !d.upstream && ids.is_empty() {
            outcome.state = State::NoMatch;
        } else {
            return Ok(Submission::Invalid);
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
    .bind(Json(&ids))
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

async fn terminal(tx: &mut Tx<'_>, generation: Uuid) -> Result<Option<Source>> {
    Ok(sqlx::query_as(
        "SELECT state,error_code,entity_id,
        CASE WHEN state='ready' AND starts_with(kind,'search_') THEN document END AS choices
        FROM source_record WHERE generation=$1 AND state NOT IN ('queued','running')",
    )
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?)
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
                WHERE e.id=$1 AND NOT e.retired AND p.body->'ids' @> $2::jsonb)",
            )
            .bind(id)
            .bind(&req.ids)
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
