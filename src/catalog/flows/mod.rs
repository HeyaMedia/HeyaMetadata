//! Lookups that a client asked for: what answers them at once, what they wait
//! for, and how they end. Several lookups can wait for one source.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use heya_metadata_api::{
    Completion, CompletionPage, Cursor, FingerprintLookup, Hit, LookupState as State,
};
pub use heya_metadata_api::{Lookup, LookupResult};
use riverqueue::{Client, InsertOpts};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    candidates::{Choice, Query},
    enrichment, fingerprint,
    lookup::{self, Plan},
    store_search,
};
use crate::{
    items,
    movies::{self, FingerprintJob, Outcome, SourceKey},
    sources,
};

type Tx<'a> = Transaction<'a, Postgres>;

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

/// The same question of the same client always has this ID.
fn id_for(client: Uuid, key: &[u8]) -> Uuid {
    let digest = Sha256::new()
        .chain_update(client.as_bytes())
        .chain_update(key)
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// What a lookup is for.
struct Question {
    id: Uuid,
    checksum: Vec<u8>,
    evidence: lookup::Discovery,
    language: String,
    item: Option<Uuid>,
    acoustic: Option<(SourceKey, fingerprint::Input)>,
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
    let question = Question {
        id: id_for(actor, input.key.as_bytes()),
        checksum: Sha256::digest(serde_json::to_vec(&input)?).to_vec(),
        language: lookup::locale(input.evidence.language.as_deref())
            .context("invalid language")?
            .to_owned(),
        item: input.candidate.or(input.entity_id),
        evidence: input.evidence,
        acoustic: None,
    };
    open(pool, jobs, actor, question, queue, false).await
}

pub async fn fingerprint(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    request: FingerprintLookup,
) -> Result<Submission> {
    let Some(source) = fingerprint::source(actor, &request.input) else {
        return Ok(Submission::Invalid);
    };
    if request.key.is_nil() {
        return Ok(Submission::Invalid);
    }
    let question = Question {
        id: id_for(actor, request.key.as_bytes()),
        checksum: Sha256::digest(format!("fingerprint:{}", source.external)).to_vec(),
        evidence: lookup::Discovery {
            kind: "recording".into(),
            ..Default::default()
        },
        language: "und".into(),
        item: None,
        acoustic: Some((source, request.input)),
    };
    open(pool, jobs, actor, question, true, false).await
}

/// The same for a fingerprint that is only identified.
pub(super) async fn identify(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    source: SourceKey,
    input: fingerprint::Input,
) -> Result<Submission> {
    let checksum = Sha256::digest(format!("fingerprint:{}", source.external)).to_vec();
    let question = Question {
        id: id_for(actor, &checksum),
        checksum,
        evidence: lookup::Discovery {
            kind: "recording".into(),
            ..Default::default()
        },
        language: "und".into(),
        item: None,
        acoustic: Some((source, input)),
    };
    open(pool, jobs, actor, question, true, true).await
}

/// A discovery has no key of its own. The same one joins while it is pending
/// and is judged again once it has ended.
pub(super) async fn discovery(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    evidence: &lookup::Discovery,
    language: &str,
) -> Result<Submission> {
    let checksum = Sha256::digest(serde_json::to_vec(evidence)?).to_vec();
    let question = Question {
        id: id_for(actor, &checksum),
        checksum,
        language: language.to_owned(),
        item: None,
        evidence: evidence.clone(),
        acoustic: None,
    };
    open(pool, jobs, actor, question, true, true).await
}

async fn open(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    question: Question,
    queue: bool,
    reopen: bool,
) -> Result<Submission> {
    let Question {
        id,
        checksum,
        evidence: mut d,
        language,
        item,
        acoustic,
    } = question;
    let previous: Option<(Vec<u8>, String)> =
        sqlx::query_as("SELECT checksum,state FROM lookups WHERE id=$1 AND client_id=$2")
            .bind(id)
            .bind(actor)
            .fetch_optional(pool)
            .await?;
    if let Some((old, state)) = previous {
        if old != checksum {
            return Ok(Submission::Conflict);
        }
        if !reopen || state == "pending" {
            return Ok(match status(pool, actor, id).await? {
                Some(result) => Submission::Result(result),
                None => Submission::Expired,
            });
        }
    }
    // Searching and ranking finish before anything is locked.
    let local = if item.is_none() && acoustic.is_none() {
        lookup::local_hits(pool, &d, &language).await?
    } else {
        Vec::new()
    };
    let mut tx = pool.begin().await?;
    let next = if let Some((source, _)) = &acoustic {
        Plan::Fetch(source.clone())
    } else if let Some(uuid) = item {
        // A search result or candidate that the client picked.
        let Some(found) = lookup::record(&mut tx, uuid).await? else {
            return Ok(Submission::Expired);
        };
        if items::kind(&d.kind) != found.kind {
            return Ok(Submission::Invalid);
        }
        if found.published {
            Plan::Ready(found.uuid)
        } else {
            let Some(key) = lookup::primary(&d.kind, &found.ids, &language) else {
                return Ok(Submission::Expired);
            };
            d.ids = found.ids;
            Plan::Fetch(key)
        }
    } else {
        lookup::plan(&mut tx, &d, &language, local).await?
    };
    let kind = items::kind(&d.kind).to_owned();
    let asked: String = d.ids.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    let text = if asked.is_empty() {
        d.query.clone()
    } else {
        Some(asked)
    };
    let code = sources::language(&mut tx, &language).await?;
    sqlx::query("DELETE FROM lookups WHERE id=$1 AND state<>'pending' AND $2")
        .bind(id)
        .bind(reopen)
        .execute(&mut *tx)
        .await?;
    let inserted = sqlx::query(
        "INSERT INTO lookups(id,client_id,language_id,kind,text,checksum,state)
         VALUES($1,$2,$3,$4::item_kind,$5,$6,'pending') ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(actor)
    .bind(code)
    .bind(&kind)
    .bind(&text)
    .bind(&checksum)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        // The same question arrived twice at once.
        tx.rollback().await?;
        return Ok(match status(pool, actor, id).await? {
            Some(result) => Submission::Result(result),
            None => Submission::Conflict,
        });
    }
    let asking = Asking {
        jobs: Some(jobs),
        actor,
        queue,
        input: acoustic.as_ref().map(|(_, input)| input),
    };
    let end = match next {
        Plan::Ready(uuid) => {
            let item = items::by_uuid(&mut tx, &[uuid])
                .await?
                .remove(&uuid)
                .context("a matched item is gone")?;
            Some(End::Item(item))
        }
        Plan::Select(hits) => Some(End::Local(hits)),
        Plan::NoMatch => Some(End::NoMatch),
        Plan::Invalid => return Ok(Submission::Invalid),
        Plan::Fetch(key) => match step(&mut tx, &asking, key).await? {
            Step::Wait(source) => {
                wait(&mut tx, id, source).await?;
                None
            }
            Step::Full => return Ok(Submission::Full),
            Step::Paused => return Ok(Submission::Paused),
            Step::NeedsPlace => return Ok(Submission::NeedsPlace),
            Step::End(end, source) => {
                if let Some(source) = source {
                    wait(&mut tx, id, source).await?;
                }
                Some(end)
            }
        },
    };
    if let Some(end) = end {
        finish(&mut tx, id, actor, end, false).await?;
    }
    tx.commit().await?;
    Ok(match status(pool, actor, id).await? {
        Some(result) => Submission::Result(result),
        None => Submission::Expired,
    })
}

async fn wait(tx: &mut Tx<'_>, lookup: Uuid, source: i32) -> Result<()> {
    sqlx::query(
        "INSERT INTO lookup_sections(lookup_id,source_id) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(lookup)
    .bind(source)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

struct Asking<'a> {
    jobs: Option<&'a Client>,
    actor: Uuid,
    queue: bool,
    input: Option<&'a fingerprint::Input>,
}

enum End {
    Item(i32),
    /// Our own records that agree, for the client to choose from.
    Local(Vec<Hit>),
    /// What a provider offers.
    Choices(Vec<Choice>),
    NoMatch,
    Failed(String),
}

enum Step {
    End(End, Option<i32>),
    Wait(i32),
    Full,
    Paused,
    NeedsPlace,
}

/// Follow a search as far as kept answers and our own records reach.
async fn step(tx: &mut Tx<'_>, asking: &Asking<'_>, mut key: SourceKey) -> Result<Step> {
    for _ in 0..8 {
        let search = key.kind.starts_with("search_");
        // MusicBrainz is our own copy. Nothing is sent to it.
        if key.provider == "musicbrainz" {
            if !search {
                let item = if key.kind == "artist_url" {
                    sqlx::query_scalar(
                        "SELECT w.item_id FROM websites w JOIN items i ON i.id=w.item_id
                         WHERE w.url=$1 AND i.kind='artist' LIMIT 1",
                    )
                    .bind(&key.external)
                    .fetch_optional(&mut **tx)
                    .await?
                } else {
                    items::find(tx, &key.kind, &[("musicbrainz", &key.external)]).await?
                };
                return Ok(Step::End(item.map_or(End::NoMatch, End::Item), None));
            }
            let choices = mirrored(tx, &key).await?;
            if let Some(next) = store_search::follow(tx, &key, &choices).await? {
                key = next;
                continue;
            }
            return Ok(Step::End(offered(choices), None));
        }
        let status = sources::status(tx, &key).await?;
        if let Some(status) = &status {
            let unusable = status.state == "failed"
                && key.provider == "deezer"
                && status.error.as_deref() == Some("invalid_response");
            let settled = match status.state.as_str() {
                "ready" | "missing" => status.fresh,
                "failed" => !status.stale,
                _ => false,
            };
            if matches!(status.state.as_str(), "waiting" | "running") {
                sources::urgent(tx, status.id).await?;
                return Ok(Step::Wait(status.id));
            }
            if settled {
                if status.state == "failed" && !unusable {
                    let code = status.error.clone().unwrap_or_else(|| "failed".into());
                    return Ok(Step::End(End::Failed(code), Some(status.id)));
                }
                if !search {
                    let item = status.item_id.filter(|_| status.state == "ready");
                    return Ok(Step::End(
                        item.map_or(End::NoMatch, End::Item),
                        Some(status.id),
                    ));
                }
                // A store is a fallback. One with no usable answer found
                // nothing, and the next one decides.
                let choices = match status.state.as_str() {
                    "ready" => answered_choices(tx, status.id, &key).await?,
                    _ => Vec::new(),
                };
                if let Some(next) = store_search::follow(tx, &key, &choices).await? {
                    key = next;
                    continue;
                }
                return Ok(Step::End(offered(choices), Some(status.id)));
            }
        }
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM providers WHERE provider=$1
                AND (paused OR blocked_until>now()+interval '15 minutes'))",
        )
        .bind(&key.provider)
        .fetch_one(&mut **tx)
        .await?;
        if blocked {
            return Ok(Step::Paused);
        }
        if !asking.queue {
            return Ok(Step::NeedsPlace);
        }
        let (open, own) = crate::limits::open(tx, asking.actor).await?;
        // This lookup is already counted.
        if open > crate::limits::ALL_QUEUE || own > crate::limits::CLIENT_QUEUE {
            return Ok(Step::Full);
        }
        let source = sources::request(
            tx,
            None,
            &key.provider,
            &key.kind,
            &key.external,
            &key.language,
        )
        .await?;
        if key.provider == "acoustid" {
            let (Some(input), Some(jobs)) = (asking.input, asking.jobs) else {
                return Ok(Step::End(End::Failed("expired".into()), None));
            };
            sqlx::query("UPDATE sources SET retry_at=NULL WHERE id=$1 AND state='waiting'")
                .bind(source)
                .execute(&mut **tx)
                .await?;
            jobs.insert(FingerprintJob {
                source_id: source,
                duration: input.duration,
                fingerprint: input.fingerprint.clone(),
            })
            .opts(InsertOpts::default().with_max_attempts(1))
            .tx(tx)
            .await?;
        } else {
            sources::urgent(tx, source).await?;
        }
        return Ok(Step::Wait(source));
    }
    Ok(Step::End(End::NoMatch, None))
}

fn offered(choices: Vec<Choice>) -> End {
    if choices.is_empty() {
        End::NoMatch
    } else {
        End::Choices(choices)
    }
}

async fn answered_choices(
    conn: &mut PgConnection,
    source: i32,
    key: &SourceKey,
) -> Result<Vec<Choice>> {
    let Some(body) = sources::body(conn, source).await? else {
        return Ok(Vec::new());
    };
    Ok(match movies::answered(&body, key) {
        Outcome::Results(choices) => choices,
        _ => Vec::new(),
    })
}

/// A MusicBrainz search, answered by the records that have the title. Songs
/// are judged by the same rules as an answer of the web service.
async fn mirrored(conn: &mut PgConnection, key: &SourceKey) -> Result<Vec<Choice>> {
    let Ok(query) = serde_json::from_str::<Query>(&key.external) else {
        return Ok(Vec::new());
    };
    let section = key.kind.trim_start_matches("search_");
    let wanted = query.store.as_ref();
    let title = wanted.map_or(query.query.as_str(), |w| w.title.as_str());
    let artist = wanted
        .and_then(|w| w.artist.as_deref())
        .or(query.artist.as_deref());
    let code = query.query.strip_prefix("isrc:");
    #[derive(sqlx::FromRow)]
    struct Row {
        uuid: Uuid,
        title: String,
        disambiguation: Option<String>,
        date: Option<String>,
        length: Option<i32>,
        video: bool,
        credit: Option<String>,
    }
    const LIMIT: usize = 500;
    let sql = |found: &str| {
        format!(
            "SELECT i.uuid,i.title,i.disambiguation,i.date,s.length_ms AS length,
                coalesce(s.is_video,false) AS video,c.credit
             FROM ({found}) f
             JOIN items i ON i.id=f.id
             LEFT JOIN songs s ON s.item_id=i.id
             LEFT JOIN albums al ON al.item_id=i.id
             LEFT JOIN releases r ON r.item_id=i.id
             LEFT JOIN LATERAL (SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position) AS credit
                 FROM artist_credit_names n WHERE n.artist_credit_id=
                   coalesce(s.artist_credit_id,al.artist_credit_id,r.artist_credit_id)) c ON true
             ORDER BY ($3::text IS NOT NULL AND strpos(fold(coalesce(c.credit,'')),fold($3))>0) DESC,
                i.votes DESC NULLS LAST,i.id
             LIMIT {LIMIT}"
        )
    };
    let rows: Vec<Row> = match code {
        Some(code) => {
            let found = "SELECT item_id AS id FROM songs WHERE isrcs @> ARRAY[$1::text] AND $2::text IS NOT NULL LIMIT 1000";
            sqlx::query_as(sqlx::AssertSqlSafe(sql(found)))
                .bind(code.to_uppercase())
                .bind(items::kind(section))
                .bind(artist)
                .fetch_all(conn)
                .await?
        }
        None => {
            let found =
                "SELECT id FROM items WHERE kind=$2::item_kind AND fold(title)=fold($1) LIMIT 5000";
            sqlx::query_as(sqlx::AssertSqlSafe(sql(found)))
                .bind(title)
                .bind(items::kind(section))
                .bind(artist)
                .fetch_all(conn)
                .await?
        }
    };
    let complete = rows.len() < LIMIT;
    if section == "recording" && wanted.is_some() {
        let count = rows.len() + usize::from(!complete);
        let data = serde_json::json!({"count": count, "recordings": rows.iter().map(|r| {
            serde_json::json!({"id": r.uuid, "title": r.title, "length": r.length,
                "disambiguation": r.disambiguation, "video": r.video,
                "artist-credit": [{"name": r.credit}]})
        }).collect::<Vec<_>>()});
        return Ok(store_search::parse_musicbrainz(key, &data).unwrap_or_default());
    }
    let folded = artist.map(lookup::name_key).filter(|a| !a.is_empty());
    Ok(rows
        .into_iter()
        .filter(|r| {
            folded.as_ref().is_none_or(|a| {
                r.credit
                    .as_deref()
                    .is_some_and(|c| lookup::name_key(c).contains(a.as_str()))
            })
        })
        .take(20)
        .map(|r| Choice {
            kind: section.to_owned(),
            ids: [("musicbrainz".to_owned(), r.uuid.to_string())].into(),
            title: r.title,
            date: r.date,
            recording: None,
            artist: r.credit,
            duration_ms: r.length.map(i64::from),
            store: None,
            bind: false,
        })
        .collect())
}

/// The items for what a provider offers. Only offered records become items.
async fn offer(tx: &mut Tx<'_>, choices: &[Choice]) -> Result<Vec<i32>> {
    let mut found = Vec::new();
    for choice in choices {
        let ids: Vec<(&str, &str)> = choice
            .ids
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if ids.is_empty() {
            continue;
        }
        let name = choice.store.as_ref().map_or(&choice.title, |s| &s.title);
        // A fingerprint names records that we already have, or none.
        let item = if choice.recording.is_some() || name.is_empty() {
            items::find(tx, &choice.kind, &ids).await?
        } else {
            Some(items::find_or_create(tx, &choice.kind, name, &ids).await?)
        };
        if let Some(item) = item
            && !found.contains(&item)
        {
            found.push(item);
        }
    }
    Ok(found)
}

/// True if the item carries every ID that the client gave.
async fn agrees(conn: &mut PgConnection, item: i32, asked: &str) -> Result<bool> {
    let (providers, values): (Vec<&str>, Vec<&str>) =
        asked.lines().filter_map(|l| l.split_once('=')).unzip();
    if providers.is_empty() {
        return Ok(true);
    }
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM unnest($2::text[],$3::text[]) w(p,v)
            WHERE NOT EXISTS(SELECT FROM external_ids e
                    WHERE e.item_id=$1 AND e.provider=w.p AND e.value=w.v)
              AND NOT (w.p='musicbrainz' AND EXISTS(SELECT FROM items
                    WHERE id=$1 AND uuid::text=lower(w.v))))",
    )
    .bind(item)
    .bind(providers)
    .bind(values)
    .fetch_one(conn)
    .await?)
}

/// Record how a lookup ended. `notify` puts it in the client's results.
async fn finish(tx: &mut Tx<'_>, id: Uuid, client: Uuid, end: End, notify: bool) -> Result<()> {
    let (mut item, mut error) = (None, None);
    let mut candidates = Vec::new();
    let mut score = None;
    let state = match end {
        End::Item(found) => {
            let asked: Option<String> = sqlx::query_scalar("SELECT text FROM lookups WHERE id=$1")
                .bind(id)
                .fetch_one(&mut **tx)
                .await?;
            // A title that was searched has no `=` lines.
            if agrees(tx, found, asked.as_deref().unwrap_or_default()).await? {
                item = Some(found);
                "ready"
            } else {
                error = Some("identity_conflict".to_owned());
                "failed"
            }
        }
        End::Local(hits) => {
            let uuids: Vec<Uuid> = hits.iter().filter_map(|h| h.id).collect();
            let ids = items::by_uuid(tx, &uuids).await?;
            candidates = uuids.iter().filter_map(|u| ids.get(u).copied()).collect();
            "needs_selection"
        }
        End::Choices(choices) => {
            candidates = offer(tx, &choices).await?;
            // A score marks what a provider offered.
            score = Some(0.0f32);
            "needs_selection"
        }
        End::NoMatch => "no_match",
        End::Failed(code) => {
            error = Some(code);
            "failed"
        }
    };
    let state = if state == "needs_selection" && candidates.is_empty() {
        "no_match"
    } else {
        state
    };
    let result: Option<i64> = if notify {
        sqlx::query_scalar(
            "UPDATE clients SET last_result=last_result+1 WHERE id=$1 RETURNING last_result",
        )
        .bind(client)
        .fetch_optional(&mut **tx)
        .await?
    } else {
        None
    };
    let updated = sqlx::query(
        "UPDATE lookups SET state=$2,item_id=$3,error=$4,result=$5,finished_at=clock_timestamp()
         WHERE id=$1 AND state='pending'",
    )
    .bind(id)
    .bind(state)
    .bind(item)
    .bind(error)
    .bind(result)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(());
    }
    if !candidates.is_empty() {
        sqlx::query(
            "INSERT INTO lookup_candidates(lookup_id,position,item_id,score)
             SELECT $1,n-1,item,$3 FROM unnest($2::int[]) WITH ORDINALITY x(item,n)
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(candidates)
        .bind(score)
        .execute(&mut **tx)
        .await?;
    }
    if let Some(item) = item {
        enrichment::plan(tx, item).await?;
    }
    Ok(())
}

/// Continue or end the lookups that wait for a source that has settled. It
/// runs in the transaction that settles the source.
pub(crate) async fn settled(tx: &mut Tx<'_>, source: i32) -> Result<()> {
    let waiting: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT l.id,l.client_id FROM lookup_sections w JOIN lookups l ON l.id=w.lookup_id
         WHERE w.source_id=$1 AND l.state='pending' ORDER BY l.client_id,l.id FOR UPDATE OF l",
    )
    .bind(source)
    .fetch_all(&mut **tx)
    .await?;
    if waiting.is_empty() {
        return Ok(());
    }
    let (key, state, error, item): (SourceKey, String, Option<String>, Option<i32>) = {
        let row: (
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<i32>,
        ) = sqlx::query_as(
            "SELECT s.provider,s.section,s.key,
                    coalesce((SELECT code FROM terms t WHERE t.id=s.language_id),'und'),
                    s.state,s.error,s.item_id
                 FROM sources s WHERE s.id=$1",
        )
        .bind(source)
        .fetch_one(&mut **tx)
        .await?;
        (
            SourceKey::new(&row.0, &row.1, &row.2, &row.3),
            row.4,
            row.5,
            row.6,
        )
    };
    // It will be asked again.
    if matches!(state.as_str(), "waiting" | "running") {
        return Ok(());
    }
    for (id, client) in waiting {
        let asking = Asking {
            jobs: None,
            actor: client,
            queue: true,
            input: None,
        };
        let search = key.kind.starts_with("search_");
        // What was just learned counts, however short it stays fresh.
        let next = match state.as_str() {
            "ready" if !search => Step::End(item.map_or(End::NoMatch, End::Item), None),
            "failed"
                if key.provider != "deezer" || error.as_deref() != Some("invalid_response") =>
            {
                let code = error.clone().unwrap_or_else(|| "failed".into());
                Step::End(End::Failed(code), None)
            }
            "missing" if !search => Step::End(End::NoMatch, None),
            _ => {
                let choices = match state.as_str() {
                    "ready" => answered_choices(tx, source, &key).await?,
                    _ => Vec::new(),
                };
                match store_search::follow(tx, &key, &choices).await? {
                    Some(next) => step(tx, &asking, next).await?,
                    None => Step::End(offered(choices), None),
                }
            }
        };
        match next {
            Step::Wait(source) => wait(tx, id, source).await?,
            Step::End(end, _) => finish(tx, id, client, end, true).await?,
            // A pause is not a miss. Let the caller ask again.
            Step::Paused | Step::Full | Step::NeedsPlace => {
                let end = End::Failed("service_unavailable".into());
                finish(tx, id, client, end, true).await?;
            }
        }
    }
    Ok(())
}

/// A receipt for a request that is not a lookup of its own.
pub(crate) async fn receipt(
    tx: &mut Tx<'_>,
    actor: Uuid,
    key: &SourceKey,
    source: i32,
) -> Result<Uuid> {
    let id = id_for(actor, format!("source:{source}").as_bytes());
    let section = key.kind.trim_start_matches("search_");
    let kind = match items::kind(section) {
        "track_video" => "song",
        "album_preview" => "release",
        "artist_url" => "artist",
        kind => kind,
    };
    sqlx::query(
        "INSERT INTO lookups(id,client_id,kind,checksum,state) VALUES($1,$2,$3::item_kind,$4,'pending')
         ON CONFLICT(id) DO UPDATE SET state='pending',finished_at=NULL,error=NULL,result=NULL,
            item_id=NULL,created_at=now()",
    )
    .bind(id)
    .bind(actor)
    .bind(kind)
    .bind(Sha256::digest(&key.external).to_vec())
    .execute(&mut **tx)
    .await?;
    wait(tx, id, source).await?;
    Ok(id)
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    result: Option<i64>,
    state: String,
    error: Option<String>,
    entity: Option<Uuid>,
}

async fn result(conn: &mut PgConnection, row: Row) -> Result<LookupResult> {
    let state = match row.state.as_str() {
        "ready" => State::Ready,
        "needs_selection" => State::NeedsSelection,
        "no_match" => State::NoMatch,
        "failed" => State::Failed,
        _ => State::Pending,
    };
    let candidates = if matches!(state, State::NeedsSelection) {
        candidates(conn, row.id).await?
    } else {
        Vec::new()
    };
    Ok(LookupResult {
        request_id: row.id,
        state,
        entity_id: row.entity,
        candidates,
        error_code: row.error,
    })
}

/// The candidates of a lookup, with what the providers' answers add to them.
async fn candidates(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Hit>> {
    let rows: Vec<(i32, Option<f32>)> = sqlx::query_as(
        "SELECT item_id,score FROM lookup_candidates WHERE lookup_id=$1 ORDER BY position",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
    let mut hits = lookup::hits(conn, &ids).await?;
    if rows.first().is_none_or(|r| r.1.is_none()) {
        return Ok(hits);
    }
    let searched: Vec<(i32, String, String, String)> = sqlx::query_as(
        "SELECT s.id,s.provider,s.section,s.key FROM lookup_sections w JOIN sources s ON s.id=w.source_id
         WHERE w.lookup_id=$1 AND s.state='ready' AND starts_with(s.section,'search_') ORDER BY s.id DESC",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let mut choices = Vec::new();
    for (source, provider, section, key) in searched {
        let key = SourceKey::new(&provider, &section, &key, "und");
        choices.extend(answered_choices(conn, source, &key).await?);
    }
    let known: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT item_id,provider,value FROM external_ids WHERE item_id=ANY($1)
         UNION ALL SELECT id,'musicbrainz',uuid::text FROM items WHERE id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut owned = BTreeMap::new();
    for (item, provider, value) in known {
        owned.insert((provider, value), item);
    }
    let uuids: BTreeMap<i32, Uuid> =
        sqlx::query_as::<_, (i32, Uuid)>("SELECT id,uuid FROM items WHERE id=ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    for hit in &mut hits {
        hit.candidate = hit.id;
    }
    for choice in choices {
        let item = choice
            .ids
            .iter()
            .find_map(|(p, v)| owned.get(&(p.clone(), v.clone())));
        let Some(uuid) = item.and_then(|item| uuids.get(item)) else {
            continue;
        };
        let Some(hit) = hits.iter_mut().find(|h| h.id == Some(*uuid)) else {
            continue;
        };
        if !choice.title.is_empty() {
            hit.title = choice.title;
        }
        hit.date = choice.date.or_else(|| hit.date.take());
        hit.artist = choice.artist.or_else(|| hit.artist.take());
        hit.duration_ms = choice.duration_ms.or(hit.duration_ms);
        hit.recording = choice.recording.or_else(|| hit.recording.take());
        hit.store = choice.store.or_else(|| hit.store.take());
    }
    Ok(hits)
}

const ROW: &str = "SELECT l.id,l.result,l.state,l.error,i.uuid AS entity
    FROM lookups l LEFT JOIN items i ON i.id=l.item_id";

pub async fn status(pool: &PgPool, actor: Uuid, id: Uuid) -> Result<Option<LookupResult>> {
    let mut conn = pool.acquire().await?;
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROW} WHERE l.id=$1 AND l.client_id=$2"
    )))
    .bind(id)
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some(result(&mut conn, row).await?)),
        None => Ok(None),
    }
}

/// The client's finished lookups after a cursor. Its stream is its own ID.
pub async fn page(pool: &PgPool, client: Uuid, cursor: &Cursor) -> Result<Option<CompletionPage>> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .await?;
    let (head, floor): (i64, i64) = sqlx::query_as(
        "SELECT c.last_result,coalesce((SELECT min(result)-1 FROM lookups l
            WHERE l.client_id=c.id AND l.result IS NOT NULL),c.last_result)
         FROM clients c WHERE c.id=$1",
    )
    .bind(client)
    .fetch_one(&mut *tx)
    .await?;
    let after = cursor.after.unwrap_or_default();
    let start = match cursor.stream_id {
        None if after == 0 => floor,
        Some(id) if id == client && (floor..=head).contains(&after) => after,
        _ => return Ok(None),
    };
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROW} WHERE l.client_id=$1 AND l.result>$2 ORDER BY l.result LIMIT $3"
    )))
    .bind(client)
    .bind(start)
    .bind(cursor.page_size())
    .fetch_all(&mut *tx)
    .await?;
    let mut completions = Vec::with_capacity(rows.len());
    for row in rows {
        let seq = row.result.unwrap_or_default();
        completions.push(Completion {
            seq,
            result: result(&mut tx, row).await?,
        });
    }
    tx.commit().await?;
    Ok(Some(CompletionPage {
        stream_id: client,
        head,
        next: completions.last().map_or(start, |c| c.seq),
        completions,
    }))
}

/// Continue lookups that a stopped worker left, and give up on old ones.
pub(crate) async fn expire(pool: &PgPool) -> Result<()> {
    let left: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT w.source_id FROM lookups l
         JOIN lookup_sections w ON w.lookup_id=l.id JOIN sources s ON s.id=w.source_id
         WHERE l.state='pending' AND s.state IN ('ready','missing','failed')
           AND NOT EXISTS(SELECT FROM lookup_sections o JOIN sources p ON p.id=o.source_id
                          WHERE o.lookup_id=l.id AND p.state IN ('waiting','running'))
         LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    for source in left {
        let mut tx = pool.begin().await?;
        settled(&mut tx, source).await?;
        tx.commit().await?;
    }
    let old: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id,client_id FROM lookups WHERE state='pending' AND created_at<now()-interval '1 hour'
         ORDER BY client_id,id LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    for (id, client) in old {
        let mut tx = pool.begin().await?;
        finish(&mut tx, id, client, End::Failed("expired".into()), true).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Drop what has served: results after 30 days, changes after 90, and searches
/// that nobody repeated.
pub(crate) async fn cleanup(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "DELETE FROM lookups WHERE id IN (SELECT id FROM lookups
         WHERE finished_at<now()-interval '30 days' ORDER BY finished_at LIMIT 1000
         FOR UPDATE SKIP LOCKED)",
    )
    .execute(pool)
    .await?;
    // Only a prefix goes, so that a reader knows what it can no longer see.
    sqlx::query(
        "WITH prefix AS (
            SELECT id,max(changed_at) OVER (ORDER BY id) AS newest FROM changes ORDER BY id LIMIT 1000
         ), removed AS (
            DELETE FROM changes WHERE id IN (SELECT id FROM prefix WHERE newest<now()-interval '90 days')
            RETURNING id
         )
         UPDATE service SET oldest_change=(SELECT max(id) FROM removed) WHERE EXISTS(SELECT FROM removed)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM provider_charges c USING provider_budgets b WHERE b.provider=c.provider
         AND c.started_at<CASE b.period WHEN 'rolling_day' THEN now()-interval '24 hours'
             ELSE date_trunc('month',now(),'UTC') END",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM sources WHERE id IN (SELECT id FROM sources s
         WHERE item_id IS NULL AND state IN ('ready','missing','failed')
           AND (starts_with(section,'search_') OR section='artist_url')
           AND checked_at<now()-interval '30 days'
           AND NOT EXISTS(SELECT FROM lookup_sections w WHERE w.source_id=s.id)
         LIMIT 500 FOR UPDATE SKIP LOCKED)",
    )
    .execute(pool)
    .await?;
    Ok(())
}
