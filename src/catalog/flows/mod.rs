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
    // Whatever our own records can answer is found before anything is locked.
    let (previous, answer) = tokio::join!(
        sqlx::query_as::<_, (Vec<u8>, String)>(
            "SELECT checksum,state FROM lookups WHERE id=$1 AND client_id=$2",
        )
        .bind(id)
        .bind(actor)
        .fetch_optional(pool),
        async {
            match &acoustic {
                Some((source, _)) => Ok(Answer::Fetch(source.clone())),
                None => answer(pool, &mut d, &language, item).await,
            }
        }
    );
    let previous = previous?;
    if let Some((old, state)) = &previous {
        if *old != checksum {
            return Ok(Submission::Conflict);
        }
        if !reopen || state == "pending" {
            return Ok(match status(pool, actor, id).await? {
                Some(result) => Submission::Result(result),
                None => Submission::Expired,
            });
        }
        sqlx::query("DELETE FROM lookups WHERE id=$1 AND state<>'pending'")
            .bind(id)
            .execute(pool)
            .await?;
    }
    let kind = items::kind(&d.kind).to_owned();
    let asked: String = d.ids.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    let text = if asked.is_empty() {
        d.query.clone()
    } else {
        Some(asked)
    };
    let code = sources::language(&mut *pool.acquire().await?, &language).await?;
    let asked = Asked {
        id,
        actor,
        code,
        kind: &kind,
        text: text.as_deref(),
        checksum: &checksum,
    };
    let key = match answer? {
        Answer::Expired => return Ok(Submission::Expired),
        Answer::Invalid => return Ok(Submission::Invalid),
        Answer::Fetch(key) => key,
        Answer::Ready(item) => {
            let result = LookupResult {
                request_id: id,
                state: State::Ready,
                entity_id: Some(item.uuid),
                candidates: Vec::new(),
                error_code: None,
            };
            if asked.keep(pool, "ready", Some(item.id), &[], None).await? {
                enrichment::on_read_item(pool, item.id);
                return Ok(Submission::Result(result));
            }
            return repeated(pool, actor, id).await;
        }
        Answer::Offer(candidates, score) => {
            let ids: Vec<Uuid> = candidates.iter().filter_map(|hit| hit.id).collect();
            let state = if ids.is_empty() {
                "no_match"
            } else {
                "needs_selection"
            };
            if asked.keep(pool, state, None, &ids, score).await? {
                return Ok(Submission::Result(LookupResult {
                    request_id: id,
                    state: if ids.is_empty() {
                        State::NoMatch
                    } else {
                        State::NeedsSelection
                    },
                    entity_id: None,
                    candidates,
                    error_code: None,
                }));
            }
            return repeated(pool, actor, id).await;
        }
    };
    let mut tx = pool.begin().await?;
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
        tx.rollback().await?;
        return repeated(pool, actor, id).await;
    }
    let asking = Asking {
        jobs: Some(jobs),
        actor,
        queue,
        input: acoustic.as_ref().map(|(_, input)| input),
    };
    match step(&mut tx, &asking, key).await? {
        Step::Wait(source) => {
            wait(&mut tx, id, source).await?;
            tx.commit().await?;
            return Ok(Submission::Result(LookupResult {
                request_id: id,
                state: State::Pending,
                entity_id: None,
                candidates: Vec::new(),
                error_code: None,
            }));
        }
        Step::Full => return Ok(Submission::Full),
        Step::Paused => return Ok(Submission::Paused),
        Step::NeedsPlace => return Ok(Submission::NeedsPlace),
        Step::End(end, source) => {
            if let Some(source) = source {
                wait(&mut tx, id, source).await?;
            }
            finish(&mut tx, id, actor, end, false).await?;
        }
    }
    tx.commit().await?;
    Ok(match status(pool, actor, id).await? {
        Some(result) => Submission::Result(result),
        None => Submission::Expired,
    })
}

/// The same question arrived twice at once.
async fn repeated(pool: &PgPool, actor: Uuid, id: Uuid) -> Result<Submission> {
    Ok(match status(pool, actor, id).await? {
        Some(result) => Submission::Result(result),
        None => Submission::Conflict,
    })
}

/// A lookup as it is stored.
struct Asked<'a> {
    id: Uuid,
    actor: Uuid,
    code: Option<i16>,
    kind: &'a str,
    text: Option<&'a str>,
    checksum: &'a [u8],
}

impl Asked<'_> {
    /// Record a lookup that is answered already. False when it exists.
    async fn keep(
        &self,
        pool: &PgPool,
        state: &str,
        item: Option<i32>,
        candidates: &[Uuid],
        score: Option<f32>,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "WITH l AS (
                INSERT INTO lookups(id,client_id,language_id,kind,text,checksum,state,item_id,finished_at)
                VALUES($1,$2,$3,$4::item_kind,$5,$6,$7,$8,clock_timestamp())
                ON CONFLICT DO NOTHING RETURNING id
             ), c AS (
                INSERT INTO lookup_candidates(lookup_id,position,item_id,score)
                SELECT l.id,x.n-1,i.id,$10 FROM l,unnest($9::uuid[]) WITH ORDINALITY x(uuid,n)
                JOIN items i ON i.uuid=x.uuid ON CONFLICT DO NOTHING
             )
             SELECT EXISTS(SELECT FROM l)",
        )
        .bind(self.id)
        .bind(self.actor)
        .bind(self.code)
        .bind(self.kind)
        .bind(self.text)
        .bind(self.checksum)
        .bind(state)
        .bind(item)
        .bind(candidates)
        .bind(score)
        .fetch_one(pool)
        .await?)
    }
}

/// What our own records say to a question.
enum Answer {
    Ready(Box<lookup::Item>),
    /// Records to choose from, or none. A score marks what a search offered.
    Offer(Vec<Hit>, Option<f32>),
    /// Only a provider can tell.
    Fetch(SourceKey),
    Expired,
    Invalid,
}

async fn answer(
    pool: &PgPool,
    d: &mut lookup::Discovery,
    language: &str,
    item: Option<Uuid>,
) -> Result<Answer> {
    let local = match item {
        None => lookup::local_hits(pool, d, language).await?,
        Some(_) => Vec::new(),
    };
    let mut conn = pool.acquire().await?;
    let barcoded = match item {
        None => released(&mut conn, d).await?,
        Some(_) => None,
    };
    let mut key = if let Some(key) = barcoded {
        key
    } else if let Some(uuid) = item {
        // A search result or candidate that the client picked.
        let Some(found) = lookup::record(&mut conn, uuid).await? else {
            return Ok(Answer::Expired);
        };
        if items::kind(&d.kind) != found.kind {
            return Ok(Answer::Invalid);
        }
        if found.published {
            return Ok(Answer::Ready(Box::new(found)));
        }
        let Some(key) = lookup::primary(&d.kind, &found.ids, language) else {
            return Ok(Answer::Expired);
        };
        d.ids = found.ids;
        key
    } else {
        match lookup::plan(&mut conn, d, language, local).await? {
            Plan::Ready(item) => return Ok(Answer::Ready(item)),
            Plan::Select(mut hits) => {
                once(&mut conn, &d.kind, &mut hits).await?;
                for hit in &mut hits {
                    hit.exact = false;
                }
                return Ok(Answer::Offer(hits, None));
            }
            Plan::NoMatch => return Ok(Answer::Offer(Vec::new(), None)),
            Plan::Invalid => return Ok(Answer::Invalid),
            Plan::Fetch(key) => key,
        }
    };
    // MusicBrainz is our own copy. Nothing is sent to it.
    for _ in 0..8 {
        if key.provider != "musicbrainz" {
            break;
        }
        if !key.kind.starts_with("search_") {
            let Some(found) = mirror_item(&mut conn, &key).await? else {
                return Ok(Answer::Offer(Vec::new(), None));
            };
            let found = lookup::item(&mut conn, found).await?;
            return Ok(if d.ids.iter().all(|(k, v)| found.ids.get(k) == Some(v)) {
                Answer::Ready(Box::new(found))
            } else {
                Answer::Fetch(key)
            });
        }
        let choices = mirrored(&mut conn, &key).await?;
        if let Some(next) = store_search::follow(&mut conn, &key, &choices).await? {
            key = next;
            continue;
        }
        let mut wanted: Vec<Uuid> = Vec::new();
        for choice in &choices {
            if let Some(id) = choice.ids.get("musicbrainz")
                && let Ok(id) = Uuid::parse_str(id)
                && !wanted.contains(&id)
            {
                wanted.push(id);
            }
        }
        if wanted.is_empty() {
            return Ok(Answer::Offer(Vec::new(), None));
        }
        let ids = items::by_uuid(&mut conn, &wanted).await?;
        let ids: Vec<i32> = wanted.iter().filter_map(|u| ids.get(u).copied()).collect();
        let mut hits = lookup::hits(&mut conn, &ids).await?;
        once(&mut conn, &d.kind, &mut hits).await?;
        for hit in &mut hits {
            hit.candidate = hit.id;
        }
        return Ok(Answer::Offer(hits, Some(0.0)));
    }
    Ok(Answer::Fetch(key))
}

/// The item that a MusicBrainz ID or a website of an artist names.
async fn mirror_item(conn: &mut PgConnection, key: &SourceKey) -> Result<Option<i32>> {
    if key.kind == "artist_url" {
        return Ok(sqlx::query_scalar(
            "SELECT w.item_id FROM websites w JOIN items i ON i.id=w.item_id
             WHERE w.url=$1 AND i.kind='artist' LIMIT 1",
        )
        .bind(&key.external)
        .fetch_optional(conn)
        .await?);
    }
    items::find(conn, &key.kind, &[("musicbrainz", &key.external)]).await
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
                let item = mirror_item(tx, &key).await?;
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
            if status.again {
                sources::request(
                    tx,
                    None,
                    &key.provider,
                    &key.kind,
                    &key.external,
                    &key.language,
                )
                .await?;
            }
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

pub(crate) async fn answered_choices(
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
    if let Some((code, wanted)) = query.query.strip_prefix("barcode:").zip(wanted) {
        return barcoded(conn, code, wanted).await;
    }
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
    // Only these have a credit.
    let table = match items::kind(section) {
        "song" => Some("songs"),
        "album" => Some("albums"),
        "release" => Some("releases"),
        _ => None,
    };
    let found = match (code, table, artist) {
        (Some(_), ..) => "SELECT i.* FROM songs s JOIN items i ON i.id=s.item_id
             WHERE s.isrcs @> ARRAY[$1::text] AND $2::text IS NOT NULL LIMIT 1000"
            .to_owned(),
        // Thousands of songs are called Intro. Then the artist's own come first,
        // and the others only when there are none.
        (None, Some(table), Some(_)) => format!(
            "WITH named AS MATERIALIZED (
                SELECT * FROM items WHERE kind=$2::item_kind AND fold(title)=fold($1) LIMIT 5000),
             theirs AS MATERIALIZED (
                SELECT DISTINCT ON (i.id) i.* FROM items a JOIN artist_credit_names n ON n.artist_id=a.id
                JOIN {table} s ON s.artist_credit_id=n.artist_credit_id
                JOIN items i ON i.id=s.item_id
                WHERE (SELECT count(*) FROM named)=5000 AND a.kind='artist'
                  AND fold(a.title)=fold($3) AND fold(i.title)=fold($1))
             SELECT * FROM theirs UNION ALL
             SELECT * FROM named WHERE NOT EXISTS(SELECT FROM theirs)"
        ),
        _ => "SELECT * FROM items WHERE kind=$2::item_kind AND fold(title)=fold($1) LIMIT 5000"
            .to_owned(),
    };
    let (length, video) = match table {
        Some("songs") => ("s.length_ms", "coalesce(s.is_video,false)"),
        _ => ("NULL::int", "false"),
    };
    let credit = table.map_or(String::new(), |table| {
        format!(
            "LEFT JOIN {table} s ON s.item_id=f.id
             LEFT JOIN LATERAL (SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position) AS credit
                 FROM artist_credit_names n WHERE n.artist_credit_id=s.artist_credit_id) c ON true"
        )
    });
    let name = if table.is_some() {
        "c.credit"
    } else {
        "NULL::text"
    };
    let sql = format!(
        "SELECT f.uuid,f.title,f.disambiguation,f.date,{length} AS length,{video} AS video,{name} AS credit
         FROM ({found}) f {credit}
         ORDER BY ($3::text IS NOT NULL AND strpos(fold(coalesce({name},'')),fold($3))>0) DESC,
            f.votes DESC NULLS LAST,f.id
         LIMIT {LIMIT}"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(code.map_or_else(|| title.to_owned(), str::to_uppercase))
        .bind(items::kind(section))
        .bind(artist)
        // A plan for any code reads all songs.
        .persistent(code.is_none())
        .fetch_all(&mut *conn)
        .await?;
    let complete = rows.len() < LIMIT;
    if section == "recording" && wanted.is_some() {
        let count = rows.len() + usize::from(!complete);
        let mut data = serde_json::json!({"count": count, "recordings": rows.iter().map(|r| {
            serde_json::json!({"id": r.uuid, "title": r.title, "length": r.length,
                "disambiguation": r.disambiguation, "video": r.video,
                "artist-credit": [{"name": r.credit}]})
        }).collect::<Vec<_>>()});
        let mut choices = store_search::parse_musicbrainz(key, &data).unwrap_or_default();
        // One code can name a recording twice. A number from the files asks
        // nobody to choose.
        if choices.len() > 1
            && wanted.is_some_and(|w| {
                w.complete() && (code.is_none() || w.clue.is_some() || w.code.is_some())
            })
        {
            let ids: Vec<Uuid> = choices
                .iter()
                .filter_map(|c| c.ids.get("musicbrainz")?.parse().ok())
                .collect();
            let uses: std::collections::HashMap<Uuid, i64> = sqlx::query_as(
                "SELECT i.uuid,(SELECT count(*) FROM tracks t WHERE t.song_id=i.id)
                 FROM items i WHERE i.uuid=ANY($1)",
            )
            .bind(&ids)
            .fetch_all(conn)
            .await?
            .into_iter()
            .collect();
            for row in data["recordings"].as_array_mut().into_iter().flatten() {
                let id = row["id"].as_str().and_then(|id| id.parse().ok());
                row["uses"] = id.and_then(|id: Uuid| uses.get(&id).copied()).into();
            }
            store_search::settle(&mut choices, &data);
        }
        return Ok(choices);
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
            barcode: None,
            bind: false,
        })
        .collect())
}

/// The MusicBrainz release with a store album's barcode. It is checked like the
/// store's own record. Releases of two albums say nothing.
/// Offer an album that was entered twice only once. Two release groups are one
/// album when artist, title and date agree and they share a barcode or a list of
/// songs. The one with MusicBrainz and song lengths stays, then the one with
/// more editions, then the older one.
async fn once(conn: &mut PgConnection, kind: &str, hits: &mut Vec<Hit>) -> Result<()> {
    if kind != "release_group" || hits.len() < 2 {
        return Ok(());
    }
    #[derive(sqlx::FromRow)]
    struct Group {
        uuid: Uuid,
        id: i32,
        musicbrainz: bool,
        measured: bool,
        editions: i64,
        codes: Vec<String>,
        lists: Vec<String>,
    }
    fn plain(text: &str) -> String {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }
    let name = |hit: &Hit| {
        Some((
            plain(&hit.title),
            plain(hit.artist.as_deref()?),
            hit.date.clone().filter(|date| !date.is_empty())?,
        ))
    };
    let ids: Vec<Uuid> = hits.iter().filter_map(|hit| hit.id).collect();
    let found: Vec<Group> = sqlx::query_as(
        "SELECT i.uuid,i.id,
            EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=i.id) AS musicbrainz,
            EXISTS (SELECT FROM releases r JOIN tracks t ON t.release_id=r.item_id
                    LEFT JOIN songs s ON s.item_id=t.song_id
                    WHERE r.album_id=i.id AND coalesce(t.length_ms,s.length_ms)>0) AS measured,
            (SELECT count(*) FROM releases r WHERE r.album_id=i.id) AS editions,
            array(SELECT DISTINCT ltrim(r.barcode,'0') FROM releases r
                  WHERE r.album_id=i.id AND ltrim(r.barcode,'0')<>'') AS codes,
            array(SELECT string_agg(fold(coalesce(t.title,n.title,'')),chr(10)
                      ORDER BY t.disc_id,t.position)
                  FROM releases r JOIN tracks t ON t.release_id=r.item_id
                  LEFT JOIN items n ON n.id=t.song_id
                  WHERE r.album_id=i.id GROUP BY r.item_id LIMIT 50) AS lists
         FROM items i WHERE i.uuid=ANY($1) AND i.kind='album'",
    )
    .bind(&ids)
    .fetch_all(conn)
    .await?;
    let better = |a: &Group, b: &Group| {
        (a.musicbrainz, a.measured, a.editions, -a.id)
            > (b.musicbrainz, b.measured, b.editions, -b.id)
    };
    let mut dropped: Vec<Uuid> = Vec::new();
    for (at, hit) in hits.iter().enumerate() {
        for other in &hits[at + 1..] {
            if name(hit).is_none() || name(hit) != name(other) {
                continue;
            }
            let group = |hit: &Hit| found.iter().find(|group| Some(group.uuid) == hit.id);
            let (Some(a), Some(b)) = (group(hit), group(other)) else {
                continue;
            };
            let same = a.codes.iter().any(|code| b.codes.contains(code))
                || a.lists.iter().any(|list| b.lists.contains(list));
            if same {
                dropped.push(if better(a, b) { b.uuid } else { a.uuid });
            }
        }
    }
    hits.retain(|hit| hit.id.is_none_or(|id| !dropped.contains(&id)));
    Ok(())
}

/// The MusicBrainz record that an album's barcode proves. A release with the
/// code must have our artist and our title, its own and not only its group's.
/// Several releases of one group answer with the group.
///
/// Without a code, a release title that is exactly ours leads to its group,
/// when the group has another title and the year agrees.
async fn released(conn: &mut PgConnection, d: &lookup::Discovery) -> Result<Option<SourceKey>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        uuid: Uuid,
        group_uuid: Option<Uuid>,
        title: String,
        credit: Option<String>,
        date: Option<String>,
        group_title: Option<String>,
    }
    let hints = d.hints.as_ref();
    let code = hints.and_then(|h| h.barcode.as_deref());
    let (Some(artist), Some(title)) = (hints.and_then(|h| h.artist.as_deref()), d.query.as_deref())
    else {
        return Ok(None);
    };
    if d.kind != "release_group" || !d.ids.is_empty() {
        return Ok(None);
    }
    const FOUND: &str = "SELECT i.uuid,g.uuid AS group_uuid,i.title,c.credit,i.date,
            g.title AS group_title
         FROM releases r JOIN items i ON i.id=r.item_id
         LEFT JOIN items g ON g.id=r.album_id
         LEFT JOIN LATERAL (SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position) AS credit
             FROM artist_credit_names n WHERE n.artist_credit_id=r.artist_credit_id) c ON true
         WHERE EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id) AND ";
    let rows: Vec<Row> = if let Some(code) = code {
        // One code is written with and without its leading zeros.
        let short = code.trim_start_matches('0');
        let mut codes = vec![code.to_owned(), short.to_owned()];
        codes.extend([12, 13, 14].map(|width| format!("{short:0>width$}")));
        let sql = format!("{FOUND}r.barcode=ANY($1) ORDER BY i.uuid LIMIT 100");
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(codes)
            .fetch_all(conn)
            .await?
    } else if d.year.is_some() {
        let sql = format!(
            "{FOUND}i.kind='release' AND fold(i.title)=fold($1) ORDER BY i.uuid LIMIT 1000"
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(title)
            .fetch_all(conn)
            .await?
    } else {
        return Ok(None);
    };
    // A cut list can hide another group of the same title.
    if rows.len() == 1000 {
        return Ok(None);
    }
    let mut wanted = store_search::Wanted::new(title, Some(artist), None);
    wanted.readings = store_search::untagged(title);
    let fitting: Vec<&Row> = rows
        .iter()
        .filter(|row| {
            row.credit
                .as_deref()
                .is_some_and(|credit| store_search::release_names(&wanted, &row.title, credit))
        })
        .collect();
    let Some(first) = fitting.first() else {
        return Ok(None);
    };
    if fitting.iter().any(|row| row.group_uuid != first.group_uuid) {
        return Ok(None);
    }
    if code.is_none() {
        let year = |date: &Option<String>| date.as_deref()?.get(..4)?.parse::<i32>().ok();
        let apart = first
            .group_title
            .as_deref()
            .is_some_and(|group| group.to_lowercase() != wanted.title);
        if !apart || !fitting.iter().any(|row| year(&row.date) == d.year) {
            return Ok(None);
        }
        return Ok(first.group_uuid.map(|group| {
            SourceKey::new("musicbrainz", "release_group", &group.to_string(), "und")
        }));
    }
    let (kind, uuid) = match (fitting.len(), first.group_uuid) {
        (1, _) => ("release", first.uuid),
        (_, Some(group)) => ("release_group", group),
        (_, None) => return Ok(None),
    };
    Ok(Some(SourceKey::new(
        "musicbrainz",
        kind,
        &uuid.to_string(),
        "und",
    )))
}

async fn barcoded(
    conn: &mut PgConnection,
    code: &str,
    wanted: &store_search::Wanted,
) -> Result<Vec<Choice>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        uuid: Uuid,
        album_id: Option<i32>,
        title: String,
        date: Option<String>,
        credit: Option<String>,
        lengths: Vec<i32>,
    }
    // One code is written with and without its leading zeros.
    let short = code.trim_start_matches('0');
    let mut codes = vec![code.to_owned(), short.to_owned()];
    codes.extend([12, 13, 14].map(|width| format!("{short:0>width$}")));
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT i.uuid,r.album_id,i.title,i.date,c.credit,
            array(SELECT coalesce(t.length_ms,s.length_ms,0) FROM tracks t
                  LEFT JOIN songs s ON s.item_id=t.song_id WHERE t.release_id=r.item_id) AS lengths
         FROM releases r JOIN items i ON i.id=r.item_id
         LEFT JOIN LATERAL (SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position) AS credit
             FROM artist_credit_names n WHERE n.artist_credit_id=r.artist_credit_id) c ON true
         WHERE r.barcode=ANY($1)
           AND EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
         ORDER BY i.uuid LIMIT 100",
    )
    .bind(&codes)
    .fetch_all(conn)
    .await?;
    let mut fitting = rows.into_iter().filter(|row| {
        let seconds = row
            .lengths
            .iter()
            .map(|&ms| (u32::try_from(ms).unwrap_or(0) + 500) / 1000)
            .collect();
        row.credit.as_deref().is_some_and(|artist| {
            store_search::fits(
                wanted,
                &store_search::Listing {
                    title: &row.title,
                    artist,
                    seconds,
                },
            )
        })
    });
    let Some(first) = fitting.next() else {
        return Ok(Vec::new());
    };
    if fitting.any(|other| other.album_id != first.album_id) {
        return Ok(Vec::new());
    }
    Ok(vec![Choice {
        kind: "release".into(),
        ids: [("musicbrainz".to_owned(), first.uuid.to_string())].into(),
        title: first.title,
        date: first.date,
        recording: None,
        artist: first.credit,
        duration_ms: None,
        store: None,
        barcode: None,
        bind: true,
    }])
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
                    CASE WHEN s.state='failed' AND s.changed_at IS NOT NULL THEN 'ready'
                        ELSE s.state END,s.error,s.item_id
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

/// How many songs the editions of each release group among some items have:
/// the fewest and the most of the official ones, or of all when none is
/// official. An edition with a disc of unknown length does not count.
const EDITION_SONGS: &str = "
SELECT i.uuid,
    coalesce(min(e.songs) FILTER (WHERE e.official), min(e.songs))::int4,
    coalesce(max(e.songs) FILTER (WHERE e.official), max(e.songs))::int4
FROM (SELECT r.album_id, coalesce(t.name='Official', false) AS official,
          sum(d.track_count) AS songs
      FROM releases r JOIN discs d ON d.release_id=r.item_id
      LEFT JOIN terms t ON t.id=r.status_id
      WHERE r.album_id=ANY($1)
      GROUP BY r.album_id, r.item_id, t.name
      HAVING min(d.track_count)>0) e
JOIN items i ON i.id=e.album_id
GROUP BY i.uuid";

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
    let songs: Vec<(Uuid, i32, i32)> = sqlx::query_as(EDITION_SONGS)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
    for (id, least, most) in songs {
        for hit in hits.iter_mut().filter(|hit| hit.id == Some(id)) {
            (hit.songs_min, hit.songs_max) = (Some(least), Some(most));
        }
    }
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
        "SELECT id,client_id FROM lookups l WHERE state='pending' AND created_at<now()-interval '1 hour'
           -- The line of a slow store can be some hours long.
           AND (created_at<now()-interval '12 hours' OR NOT EXISTS(
               SELECT FROM lookup_sections w JOIN sources s ON s.id=w.source_id
               JOIN providers p ON p.provider=s.provider
               WHERE w.lookup_id=l.id AND s.state IN ('waiting','running') AND p.interval_ms>=2000))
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
    // Whoever numbers a change locks the row of `service` first and deletes
    // rows of the list after it. This takes them in the same order.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM service FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "WITH prefix AS (
            SELECT id,max(changed_at) OVER (ORDER BY id) AS newest FROM changes ORDER BY id LIMIT 1000
         ), removed AS (
            DELETE FROM changes WHERE id IN (SELECT id FROM prefix WHERE newest<now()-interval '90 days')
            RETURNING id
         )
         UPDATE service SET oldest_change=(SELECT max(id) FROM removed) WHERE EXISTS(SELECT FROM removed)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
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
