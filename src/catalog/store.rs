use std::collections::BTreeSet;

use super::{
    merge::{self, Input},
    model::*,
};
use crate::movies::SourceKey;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

pub type Tx<'a> = Transaction<'a, Postgres>;
type SavedSource = (
    Option<Uuid>,
    Option<Json<Facts>>,
    Option<Uuid>,
    Option<Vec<u8>>,
);
pub(super) async fn source_facts(
    local: Option<Json<Facts>>,
    id: Option<Uuid>,
    sha: Option<Vec<u8>>,
) -> Result<Option<Facts>> {
    if let Some(id) = id {
        let mut remote = crate::archive::evidence::documents::<Facts>(&[(
            id,
            sha.context("missing archive hash")?,
        )])
        .await?;
        Ok(Some(
            remote.remove(&id).context("missing archive document")?,
        ))
    } else {
        Ok(local.map(|doc| doc.0))
    }
}

// Identity decisions read claims and then write them. Music publications run
// side by side: each shares this gate and locks the claims and the record it
// changes. Everything else takes the gate and the stream row for itself. The
// advisory gate queues fairly, which row locks alone would not.
const IDENTITY_GATE: i64 = 27090343;
const CLAIM_SEED: i64 = 27090344;
const ENTITY_SEED: i64 = 27090345;
/// Above this many new identities one publication excludes the others instead,
/// so that it cannot fill the server's lock table.
const MOST_CLAIM_LOCKS: usize = 256;

/// Exclude every other publication until this transaction ends.
#[track_caller]
pub fn lock(tx: &mut Tx<'_>) -> impl Future<Output = Result<()>> {
    let caller = std::panic::Location::caller();
    async move {
        let started = std::time::Instant::now();
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(IDENTITY_GATE)
            .execute(&mut **tx)
            .await?;
        sqlx::query("SELECT head FROM stream FOR UPDATE")
            .execute(&mut **tx)
            .await?;
        tracing::info!(
            %caller,
            waited_ms = started.elapsed().as_millis() as u64,
            "took the whole gate"
        );
        Ok(())
    }
}

// KEY SHARE still excludes a FOR UPDATE, but lets a commit advance the head.
async fn share(tx: &mut Tx<'_>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(IDENTITY_GATE)
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT head FROM stream FOR KEY SHARE")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn lock_entity(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text,$2))")
        .bind(id)
        .bind(ENTITY_SEED)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Hold off changes to the claims of one record, without stopping others.
pub(crate) async fn lock_record(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    share(tx).await?;
    lock_entity(tx, id).await
}

pub(crate) fn claim_key(kind: &str, scheme: &str, value: &str) -> String {
    format!("{kind}\u{1f}{scheme}\u{1f}{value}")
}

/// Share the gate and lock these claims, all at once and in one order, so that
/// two transactions cannot wait for each other. Returns false, with nothing
/// locked, when the caller has to use `lock` instead.
pub(crate) async fn lock_claims(tx: &mut Tx<'_>, keys: &[String]) -> Result<bool> {
    if keys.len() > MOST_CLAIM_LOCKS {
        return Ok(false);
    }
    share(tx).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(key) FROM (
           SELECT DISTINCT hashtextextended(x,$2) AS key FROM unnest($1::text[]) x ORDER BY 1
         ) keys",
    )
    .bind(keys)
    .bind(CLAIM_SEED)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// Whether a publication writes only its own record and stubs for its links, so
/// that it may run beside others. A series, anime or season publication also
/// writes its seasons and episodes. Every other provider writes elsewhere too.
fn narrow(key: &SourceKey) -> bool {
    super::music::mergeable(&key.kind)
        || matches!(key.kind.as_str(), "movie" | "episode" | "anime_episode")
            && matches!(key.provider.as_str(), "tmdb" | "omdb")
}

/// Lock what one such publication can create: its own claims and the stubs
/// that `relations::attach` adds for links nobody has named before.
async fn lock_narrow(tx: &mut Tx<'_>, key: &SourceKey, facts: &Facts) -> Result<bool> {
    // Two records under these claims may be joined, which moves claims and
    // rebuilds other records. That needs the whole gate. Count them as `publish`
    // will: without the store claims that another record keeps.
    let kind = key.kind.as_str();
    let mut owned = facts.ids.clone();
    let verified = key.provider == "musicbrainz"
        && (owned.get("musicbrainz") == Some(&key.external)
            || super::music::mergeable(kind) && super::music::mbid(&key.external).is_some());
    if verified {
        music_claims(tx, kind, &mut owned).await?;
    }
    if resolve(&mut **tx, kind, &owned).await?.len() > 1 {
        tracing::info!(kind, "publication takes the whole gate to join records");
        return Ok(false);
    }
    let links: BTreeSet<_> = facts
        .links
        .iter()
        .filter_map(|link| link.target.as_ref())
        .filter(|target| super::relations::names_identity(target))
        .collect();
    let new: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT r.kind,r.scheme,r.value
         FROM jsonb_to_recordset($1) AS r(kind text,scheme text,value text)
         WHERE NOT EXISTS (SELECT FROM claim c
             WHERE (c.kind,c.scheme,c.value)=(r.kind,r.scheme,r.value))",
    )
    .bind(Json(&links))
    .fetch_all(&mut **tx)
    .await?;
    let keys: Vec<String> = facts
        .ids
        .iter()
        .map(|(scheme, value)| claim_key(kind, scheme, value))
        .chain(new.iter().map(|(k, s, v)| claim_key(k, s, v)))
        .collect();
    // A savepoint, so that the locks can be given back.
    let mut attempt = sqlx::Connection::begin(&mut **tx).await?;
    if !lock_claims(&mut attempt, &keys).await? {
        tracing::info!(
            kind,
            new = new.len(),
            "publication takes the whole gate for new links"
        );
        return Ok(false);
    }
    // Nobody else can add these claims now. A second record may have appeared
    // while we waited, and joining it needs the whole gate.
    if resolve(&mut *attempt, kind, &owned).await?.len() > 1 {
        attempt.rollback().await?;
        return Ok(false);
    }
    attempt.commit().await?;
    Ok(true)
}

pub async fn resolve<'a>(
    db: impl sqlx::PgExecutor<'a>,
    kind: &str,
    ids: &Claims,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT entity_id FROM claim JOIN jsonb_each_text($2) x
         ON scheme=x.key AND claim.value=x.value WHERE kind=$1 ORDER BY entity_id",
    )
    .bind(kind)
    .bind(Json(ids))
    .fetch_all(db)
    .await?)
}

// Only a provider response or an audited operator action may establish a claim.
// Never let a user-supplied hint stitch two existing records together.
pub(super) async fn identify(tx: &mut Tx<'_>, kind: &str, claims: &Claims) -> Result<Option<Uuid>> {
    let known = resolve(&mut **tx, kind, claims).await?;
    if known.len() > 1 {
        return Ok(None);
    }
    let id = if let Some(&id) = known.first() {
        // Held until commit, so that the next writer of this record sees ours.
        lock_entity(tx, id).await?;
        // The writer we may have waited for can have moved or withdrawn a claim.
        ensure!(
            resolve(&mut **tx, kind, claims).await? == known,
            "identity changed during publication"
        );
        let conflict: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM claim WHERE entity_id=$1
            AND ($2::jsonb->>scheme)<>value) OR (SELECT retired FROM entity WHERE id=$1)",
        )
        .bind(id)
        .bind(Json(claims))
        .fetch_one(&mut **tx)
        .await?;
        if conflict {
            return Ok(None);
        }
        id
    } else {
        sqlx::query_scalar("INSERT INTO entity(kind) VALUES($1) RETURNING id")
            .bind(kind)
            .fetch_one(&mut **tx)
            .await?
    };
    sqlx::query("INSERT INTO claim(kind,scheme,value,entity_id) SELECT $1,key,value,$2 FROM jsonb_each_text($3)
        ON CONFLICT DO NOTHING")
        .bind(kind).bind(id).bind(Json(claims)).execute(&mut **tx).await?;
    Ok(Some(id))
}

// A MusicBrainz URL may describe the same music on an already published
// storefront edition. Keep the relation as evidence without taking over
// another UUID or using it to reject the directly verified MBID. The raw
// observation retains every URL. Rebuild uses this same ownership rule.
async fn music_claims(tx: &mut Tx<'_>, kind: &str, ids: &mut Claims) -> Result<()> {
    let Some(mbid) = ids.get("musicbrainz") else {
        return Ok(());
    };
    if !matches!(kind, "release" | "recording") || ids.len() == 1 {
        return Ok(());
    }
    let occupied: Vec<String> = sqlx::query_scalar(
        "SELECT c.scheme FROM claim c JOIN jsonb_each_text($2) x
            ON c.scheme=x.key AND c.value=x.value
         WHERE c.kind=$1 AND c.scheme<>'musicbrainz'
           AND NOT EXISTS (SELECT FROM claim m WHERE m.entity_id=c.entity_id
                            AND m.scheme='musicbrainz' AND m.value=$3)
           AND (EXISTS (SELECT FROM projection p WHERE p.entity_id=c.entity_id)
             OR EXISTS (SELECT FROM claim m WHERE m.entity_id=c.entity_id AND m.scheme='musicbrainz'))"
    ).bind(kind).bind(Json(&*ids)).bind(mbid).fetch_all(&mut **tx).await?;
    for scheme in occupied {
        ids.remove(&scheme);
    }
    Ok(())
}

/// The placeholders that `join_references` would absorb, when it may.
struct Join {
    keep: Uuid,
    others: Vec<Uuid>,
    parents: Vec<Uuid>,
}

/// Whether `join_references` would join anything. It reads only, so a caller
/// can ask before it stops every publication.
pub(crate) async fn would_join(
    conn: &mut sqlx::PgConnection,
    key: &SourceKey,
    claims: &Claims,
) -> Result<bool> {
    Ok(joinable(conn, key, claims).await?.is_some())
}

async fn joinable(
    conn: &mut sqlx::PgConnection,
    key: &SourceKey,
    claims: &Claims,
) -> Result<Option<Join>> {
    let scheme = match (key.provider.as_str(), key.kind.as_str()) {
        ("tmdb", "episode" | "anime_episode") => "tmdb_order",
        ("musicbrainz", "release" | "recording" | "artist") => "musicbrainz",
        _ => return Ok(None),
    };
    if claims.get(scheme) != Some(&key.external) || claims.len() < 2 {
        return Ok(None);
    }
    let ids: Vec<(Uuid, String,bool)> = sqlx::query_as(
        "SELECT entity_id,scheme, EXISTS(SELECT FROM projection p WHERE p.entity_id=claim.entity_id)
         FROM claim JOIN jsonb_each_text($2) x
         ON claim.scheme=x.key AND claim.value=x.value WHERE kind=$1 ORDER BY claim.scheme,entity_id",
    )
    .bind(&key.kind)
    .bind(Json(claims))
    .fetch_all(&mut *conn)
    .await?;
    let primary = ids.iter().find(|(_, s, _)| s == scheme);
    // When the authoritative MusicBrainz response arrives late, prefer the
    // existing published artist. A second published artist vetoes the join.
    let published = ids
        .iter()
        .find(|(_, _, saved)| *saved && key.kind == "artist" && scheme == "musicbrainz");
    let Some(&(keep, _, _)) = published
        .or(primary)
        .or_else(|| (scheme == "musicbrainz").then(|| ids.first()).flatten())
    else {
        return Ok(None);
    };
    let others: Vec<_> = ids
        .iter()
        .map(|(id, _, _)| *id)
        .filter(|id| *id != keep)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if others.is_empty() {
        return Ok(None);
    }
    let mut guarded = others.clone();
    if primary.is_none() && published.is_none() {
        guarded.push(keep);
    }
    let safe:bool=sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM entity WHERE (id=ANY($1) OR id=$2) AND retired)
          AND NOT EXISTS(SELECT FROM identity_decision WHERE original=ANY($1) OR target=ANY($1)
              OR (action='reject' AND (original=$2 OR target=$2)))
          AND NOT EXISTS(SELECT FROM claim WHERE entity_id=ANY($1) GROUP BY entity_id HAVING count(*)>1)
          AND NOT EXISTS(SELECT FROM claim WHERE entity_id=$2 AND ($3::jsonb->>scheme)<>value)
          AND NOT EXISTS(SELECT FROM source_record WHERE entity_id=ANY($1))
          AND NOT EXISTS(SELECT FROM imported_source WHERE entity_id=ANY($1))
          AND NOT EXISTS(SELECT FROM projection WHERE entity_id=ANY($1))")
        .bind(&guarded).bind(keep).bind(Json(claims)).fetch_one(&mut *conn).await?;
    if !safe {
        return Ok(None);
    }
    let parents: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT source FROM dependency WHERE target=ANY($1) ORDER BY source LIMIT 21",
    )
    .bind(&others)
    .fetch_all(&mut *conn)
    .await?;
    if parents.len() > 20 {
        return Ok(None);
    }
    Ok(Some(Join {
        keep,
        others,
        parents,
    }))
}

// A season and a TVDB order (or two discographies) can reserve separate
// placeholders for one item. Only absorb untouched, single-claim placeholders
// when the primary provider directly attests both IDs in this response.
pub(crate) async fn join_references(
    tx: &mut Tx<'_>,
    key: &SourceKey,
    claims: &Claims,
) -> Result<u64> {
    let (joined, parents) = join_claims(tx, key, claims).await?;
    for id in parents {
        rebuild_locked(tx, id).await?;
    }
    Ok(joined)
}

/// Join the records and name those that link to them. They still have to be
/// rebuilt, which is slow and need not happen in the same transaction.
pub(crate) async fn join_claims(
    tx: &mut Tx<'_>,
    key: &SourceKey,
    claims: &Claims,
) -> Result<(u64, Vec<Uuid>)> {
    let Some(Join {
        keep,
        others,
        parents,
    }) = joinable(tx, key, claims).await?
    else {
        return Ok((0, Vec::new()));
    };
    sqlx::query("UPDATE claim SET entity_id=$2 WHERE entity_id=ANY($1)")
        .bind(&others)
        .bind(keep)
        .execute(&mut **tx)
        .await?;
    let joined = sqlx::query("UPDATE entity SET retired=true,redirect=$2 WHERE id=ANY($1)")
        .bind(&others)
        .bind(keep)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    for id in others {
        change(tx, id, "und", 1, "redirect", Some(keep)).await?;
    }
    Ok((joined, parents))
}

/// Rebuild one record that links elsewhere, beside other publications. Asking
/// for the whole gate would hold up every one of them until those under way
/// have finished.
pub(crate) async fn rebuild_alone(pool: &PgPool, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock_record(&mut tx, id).await?;
    rebuild_locked(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn publish(
    tx: &mut Tx<'_>,
    key: &SourceKey,
    generation: Uuid,
    facts: &Facts,
    legacy: Option<&crate::movies::Movie>,
) -> Result<bool> {
    // Read the last reply before the gate, since it can come from the archive.
    // The caller holds this source row, so it cannot change meanwhile.
    let (owner, saved, archived, sha): SavedSource = sqlx::query_as(
        "SELECT entity_id,CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END,archive_id,archive_sha FROM source_record WHERE generation=$1",
    )
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    let previous = source_facts(saved, archived, sha).await?;
    let shared = narrow(key) && lock_narrow(tx, key, facts).await?;
    if !shared {
        let started = std::time::Instant::now();
        lock(tx).await?;
        tracing::info!(
            provider = key.provider,
            kind = key.kind,
            waited_ms = started.elapsed().as_millis() as u64,
            "publication holds the whole gate"
        );
    }
    let valid: bool = sqlx::query_scalar(
        "SELECT lease_until>clock_timestamp() AND deadline>clock_timestamp()
        FROM source_record WHERE generation=$1",
    )
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    ensure!(valid, "lease expired before publication");
    ensure!(!facts.ids.is_empty(), "source missing identity");
    if key.provider == "musicbrainz"
        && key.kind == "artist"
        && facts
            .metrics
            .contains_key("musicbrainz.release_groups.through")
        && key.external.parse::<Uuid>().is_ok()
    {
        sqlx::query("UPDATE source_record SET adapter=$2 WHERE generation=$1 AND adapter<$2")
            .bind(generation)
            .bind(super::music::ARTIST_ADAPTER)
            .execute(&mut **tx)
            .await?;
    }
    if previous.is_some_and(|previous| facts.loses_sections(&previous)) {
        sqlx::query("UPDATE source_record SET state='failed',error_code='incomplete_response',lease_until=NULL WHERE generation=$1")
            .bind(generation).execute(&mut **tx).await?;
        return Ok(true);
    }
    if let Some(owner) = owner {
        let anchored: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM claim WHERE entity_id=$1 AND ($2::jsonb->>scheme)=value)",
        )
        .bind(owner)
        .bind(Json(&facts.ids))
        .fetch_one(&mut **tx)
        .await?;
        if !anchored {
            return Ok(false);
        }
    }
    let mut claims = facts.ids.clone();
    if super::crosswalk::contradicted(tx, key, facts)
        .await?
        .is_some()
    {
        claims.remove("tvdb");
    }
    // A merged music entity has a permanent redirect. Resolve ownership using
    // the verified target, but keep the receipt on its original source key.
    let target = claims
        .get("musicbrainz")
        .filter(|id| {
            key.provider == "musicbrainz"
                && super::music::mergeable(&key.kind)
                && super::music::mbid(&key.external).is_some()
                && **id != key.external
        })
        .map(|id| SourceKey::new("musicbrainz", &key.kind, id, &key.language));
    let identity = target.as_ref().unwrap_or(key);
    if identity.provider == "musicbrainz" && claims.get("musicbrainz") == Some(&identity.external) {
        music_claims(tx, &identity.kind, &mut claims).await?;
    }
    // A narrow publication found at most one record under its claims, so it has
    // nothing to join, and a join is not safe beside other publications.
    if !shared {
        join_references(tx, identity, &claims).await?;
    }
    let Some(id) = identify(tx, &key.kind, &claims).await? else {
        return Ok(false);
    };
    if key.provider == "anime_lists" {
        super::enrichment::mapped(tx, id, &key.external, facts).await?;
    }
    // Future ensures have the verified TVmaze ID. Keep the receipt on the same
    // generation and make its detail the cache hit for those requests.
    if key.provider == "tvmaze" && super::tvmaze::lookup(&key.external).is_some() {
        sqlx::query(
            "UPDATE source_record s SET external=$2,continuation=NULL
            WHERE s.generation=$1 AND NOT EXISTS (SELECT FROM source_record other
              WHERE other.provider=s.provider AND other.kind=s.kind
                AND other.language=s.language AND other.external=$2)",
        )
        .bind(generation)
        .bind(&claims["tvmaze"])
        .execute(&mut **tx)
        .await?;
    }
    if key.provider == "tvdb" {
        super::translations::following(tx, key, facts).await?;
    }
    let normalized = serde_json::to_value(facts)?;
    let digest = Sha256::digest(serde_json::to_vec(&normalized)?).to_vec();
    let movie = legacy.map(serde_json::to_value).transpose()?;
    // A MusicBrainz record is read from `mb`. Its source row only says that it
    // was answered, so it holds no document and the digest tells a change.
    let mirrored = super::served::ON && key.provider == "musicbrainz";
    let document = movie.as_ref().unwrap_or(&normalized);
    // An identical refresh renews freshness without duplicating history or
    // rewriting the compact PostgreSQL representation.
    if archived.is_some()
        && sqlx::query(
            "UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,
            checked_at=now(),fresh_until=now()+interval '24 hours'
            WHERE generation=$1 AND entity_id=$2 AND digest=$3 AND (facts IS NULL OR
              CASE WHEN movie_sha IS NULL THEN document=$4 ELSE movie_sha=sha256(convert_to($4::jsonb::text,'UTF8')) END)",
        )
        .bind(generation)
        .bind(id)
        .bind(&digest)
        .bind(Json(document))
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1
    {
        rebuild_locked(tx, id).await?;
        return Ok(true);
    }
    if crate::archive::catalog_enabled() && !mirrored {
        let written = crate::archive::evidence::publish(
            tx,
            generation,
            id,
            &normalized,
            movie.as_ref(),
            &digest,
        )
        .await?;
        save_facts(tx, key, generation, facts).await?;
        // The archive takes the observation while the record is rebuilt. Both
        // must succeed before the caller can commit.
        let (written, rebuilt) = tokio::join!(written, rebuild_locked(tx, id));
        written?;
        rebuilt?;
        return Ok(true);
    }
    let written = sqlx::query(
        "UPDATE source_record SET state='ready',lease_until=NULL,error_code=NULL,checked_at=now(),
            fresh_until=now()+interval '24 hours',revision=revision+
             (CASE WHEN $6 OR archive_id IS NOT NULL AND facts IS NULL THEN digest IS DISTINCT FROM $5
                   ELSE document IS DISTINCT FROM $2 END)::integer,
            document=$2, facts=$3, entity_id=$4,digest=$5,archive_id=NULL,archive_sha=NULL
         WHERE generation=$1",
    )
    .bind(generation)
    .bind((!mirrored).then(|| Json(document)))
    .bind(legacy.map(|_| Json(&normalized)))
    .bind(id)
    .bind(digest)
    .bind(mirrored)
    .execute(&mut **tx)
    .await?;
    ensure!(written.rows_affected() == 1, "lost generation");
    save_facts(tx, key, generation, facts).await?;
    rebuild_locked(tx, id).await?;
    Ok(true)
}

/// The typed copy of what a source says. MusicBrainz is read from `mb`.
async fn save_facts(
    tx: &mut Tx<'_>,
    key: &SourceKey,
    generation: Uuid,
    facts: &Facts,
) -> Result<()> {
    if key.provider == "musicbrainz" {
        return Ok(());
    }
    let source: i32 =
        sqlx::query_scalar("SELECT source_key FROM source_record WHERE generation=$1")
            .bind(generation)
            .fetch_one(&mut **tx)
            .await?;
    super::facts::save(tx, source, facts).await?;
    Ok(())
}

/// Give a record that only our MusicBrainz copy describes its identity, the
/// identities that it links to and its row. Nothing of the record is copied.
pub(super) async fn open_mirrored(pool: &PgPool, kind: &str, mbid: Uuid) -> Result<Option<Uuid>> {
    let external = mbid.to_string();
    let known: Option<Uuid> = sqlx::query_scalar(
        "SELECT c.entity_id FROM claim c JOIN entity e ON e.id=c.entity_id AND NOT e.retired
         WHERE c.kind=$1 AND c.scheme='musicbrainz' AND c.value=$2
           AND EXISTS (SELECT FROM projection p WHERE p.entity_id=c.entity_id)",
    )
    .bind(kind)
    .bind(&external)
    .fetch_optional(pool)
    .await?;
    if known.is_some() {
        return Ok(known);
    }
    let key = SourceKey::new("musicbrainz", kind, &external, "und");
    let Some(facts) = crate::musicbrainz::facts(pool, &key)
        .await?
        .filter(|f| f.links.len() <= 10_000)
    else {
        return Ok(None);
    };
    let mut tx = pool.begin().await?;
    let shared = narrow(&key) && lock_narrow(&mut tx, &key, &facts).await?;
    if !shared {
        lock(&mut tx).await?;
    }
    let mut claims = facts.ids;
    if claims.get("musicbrainz") == Some(&external) {
        music_claims(&mut tx, kind, &mut claims).await?;
    }
    if !shared {
        join_references(&mut tx, &key, &claims).await?;
    }
    let Some(id) = identify(&mut tx, kind, &claims).await? else {
        return Ok(None);
    };
    rebuild_locked(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Some(id))
}

pub async fn change(
    tx: &mut Tx<'_>,
    id: Uuid,
    language: &str,
    revision: i64,
    action: &str,
    target: Option<Uuid>,
) -> Result<()> {
    if action != "upsert" {
        crate::archive::catalog::withdraw(tx, id, language).await?;
    }
    // The feed position is assigned during commit, by the trigger that
    // `db::connect` puts on this session's table. The stream row is then locked
    // for that moment only, and positions still become visible in order.
    sqlx::query("INSERT INTO pending_change(entity_id,language,revision,action,target) VALUES($1,$2,$3,$4,$5)")
        .bind(id).bind(language).bind(revision).bind(action).bind(target).execute(&mut **tx).await?;
    Ok(())
}

pub async fn rebuild_locked(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    // A cached source season can arrive after the mapping. Republish only its
    // parent and the derived seasons, never enqueue work from this path.
    let parent: Option<(Uuid,bool)> = sqlx::query_as(
        "SELECT a.entity_id,true FROM claim c
           JOIN claim a ON a.kind=CASE c.kind WHEN 'anime_season' THEN 'anime' ELSE 'tv' END
              AND a.scheme='tvdb' AND a.value=split_part(c.value,'/',1)
           JOIN entity e ON e.id=a.entity_id AND NOT e.retired AND e.redirect IS NULL
         WHERE c.entity_id=$1 AND c.kind IN ('season','anime_season') AND c.scheme='tvdb_order'
         UNION ALL
         SELECT a.entity_id, c.scheme='thexem_order' FROM claim c
           JOIN claim a ON a.kind='anime' AND a.scheme='tmdb' AND a.value=split_part(c.value,'/',1)
           JOIN entity e ON e.id=a.entity_id AND NOT e.retired
         WHERE c.entity_id=$1 AND c.kind='anime_season'
           AND (c.scheme='thexem_order' OR (c.scheme='tmdb_order' AND split_part(c.value,'/',2)='1'
             AND EXISTS (SELECT FROM source_record WHERE entity_id=e.id AND provider='thexem' AND document IS NOT NULL)))")
        .bind(id).fetch_optional(&mut **tx).await?;
    if !matches!(parent, Some((_, true))) {
        project(tx, id).await?;
    }
    if let Some((parent, _)) = parent {
        project(tx, parent).await?;
    }
    Ok(())
}

/// One saved source answer about a record.
pub(super) struct Observed {
    pub provider: String,
    pub language: String,
    pub external: String,
    /// Microseconds, to choose the newest watch directory.
    pub checked: Option<i64>,
    pub facts: Facts,
}

/// The sources of one record, as its editions are merged from them.
pub(super) struct Gathered {
    pub sources: Vec<Input>,
    /// TVDB pages of episode names, which describe other records.
    pub translations: Vec<(String, Facts)>,
    /// The editions to build.
    pub languages: BTreeSet<String>,
    pub watch: Option<WatchAvailability>,
}

/// `observed` comes in the order of provider, language and external ID.
pub(super) fn gather(observed: Vec<Observed>, ids: &Claims) -> Gathered {
    let mut sources = Vec::new();
    let mut translations = Vec::new();
    let mut languages = BTreeSet::new();
    // Watch availability is independent of the requested text language.
    // A standalone refresh must not replace the primary TMDb detail.
    let mut watch: Option<(Option<i64>, WatchAvailability)> = None;
    for Observed {
        provider,
        language,
        external,
        checked,
        mut facts,
    } in observed
    {
        if provider == "tmdb" {
            if let Some(data) = facts.watch.take()
                && watch.as_ref().is_none_or(|(time, _)| checked > *time)
            {
                watch = Some((checked, data));
            }
            if external.ends_with("/watch/providers") {
                continue;
            }
        }
        // An episode ID that was withdrawn must not return through its source.
        if provider == "tmdb"
            && external.matches('/').count() == 2
            && facts.ids.get("tvdb") != ids.get("tvdb")
        {
            facts.ids.remove("tvdb");
        }
        // Episode names in other languages do not describe this record.
        if provider == "tvdb" && super::translations::is_page(&external) {
            translations.push((language, facts));
            continue;
        }
        if provider == "anidb" && facts.detail.is_some() {
            facts = super::anime::scoped_entry(&external, facts);
        }
        if facts.detail.is_some() && language != "und" {
            languages.insert(language.clone());
        }
        sources.push(Input {
            provider,
            external,
            language,
            facts,
        });
    }
    if languages.is_empty() {
        languages.insert("und".to_owned());
    }
    Gathered {
        sources,
        translations,
        languages,
        watch: watch.map(|(_, data)| data),
    }
}

/// The edition of a record in one language, before anything that needs other
/// records.
pub(super) fn merged(
    id: Uuid,
    ids: Claims,
    language: &str,
    sources: &[Input],
    watch: Option<&WatchAvailability>,
) -> Option<(Record, Vec<Link>)> {
    let (mut record, mut links) = merge::combine(id, ids, language, sources)?;
    if let Some(data) = watch {
        let mut data = data.clone();
        super::watch::apply_title_links(&mut data, &record.detail);
        record.watch = Some(data);
        record.evidence.insert(
            "watch".into(),
            Evidence {
                source: "tmdb".into(),
                language: None,
                rule: "justwatch_regions".into(),
            },
        );
    }
    super::anime::order::apply(&mut record, &mut links);
    super::anime::partition(&mut links);
    Some((record, links))
}

/// Only a verified ID can collapse duplicate credits. Preserve distinct roles,
/// disc positions, and numbering assertions even if names or dates coincide.
pub(super) fn dedupe_credits(links: &mut Vec<Link>) {
    let mut seen = BTreeSet::new();
    links.retain(|l| {
        let Some(target) = l.entity_id else {
            return true;
        };
        !matches!(
            l.relation.as_str(),
            "cast" | "crew" | "guest_stars" | "studio" | "network" | "creator" | "filmography"
        ) || seen.insert((
            target,
            l.relation.clone(),
            l.role.clone(),
            l.character.clone(),
        ))
    });
}

pub(super) fn count(record: &mut Record, links: &[Link]) {
    record.counts.clear();
    for link in links {
        *record.counts.entry(link.relation.clone()).or_default() += 1;
    }
}

async fn project(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    ensure!(
        sqlx::query_scalar::<_, bool>("SELECT NOT retired FROM entity WHERE id=$1")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
        "retired entity"
    );
    super::crosswalk::withdraw(tx, id).await?;
    let ids: Claims =
        sqlx::query_as::<_, (String, String)>("SELECT scheme,value FROM claim WHERE entity_id=$1")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect();
    type Observation = (
        String,
        String,
        String,
        Option<Json<Facts>>,
        Option<i64>,
        Option<Uuid>,
        Option<Vec<u8>>,
    );
    let observed = if super::served::ON {
        let (_, mut all) = super::compose::observed(super::served::pool()?, tx, &[id]).await?;
        all.remove(&id).unwrap_or_default()
    } else {
        let rows: Vec<Observation> = sqlx::query_as(
        "SELECT provider, language, external, CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END,
                (extract(epoch from checked_at)*1000000)::bigint,archive_id,archive_sha FROM source_record
         WHERE entity_id=$1 AND document IS NOT NULL
         UNION ALL SELECT provider,'und',external,CASE WHEN archive_id IS NULL THEN facts END,NULL::bigint,archive_id,archive_sha FROM imported_source WHERE entity_id=$1 ORDER BY 1,2,3",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
        let refs: Vec<_> = rows
            .iter()
            .filter_map(|row| row.5.zip(row.6.clone()))
            .collect();
        let mut remote = crate::archive::evidence::documents::<Facts>(&refs).await?;
        let mut observed = Vec::with_capacity(rows.len());
        for (provider, language, external, local, checked, archive_id, _) in rows {
            let facts = match archive_id {
                Some(key) => remote.remove(&key).context("missing source evidence")?,
                None => local.context("missing local source")?.0,
            };
            observed.push(Observed {
                provider,
                language,
                external,
                checked,
                facts,
            });
        }
        observed
    };
    let Gathered {
        sources,
        translations,
        languages,
        watch,
    } = gather(observed, &ids);
    sqlx::query("DELETE FROM dependency WHERE source=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let mut mapped = BTreeSet::new();
    let mut anime = false;
    let localized = !languages.contains("und");
    let mut saved = false;
    for language in languages {
        let Some((mut record, mut links)) =
            merged(id, ids.clone(), &language, &sources, watch.as_ref())
        else {
            continue;
        };
        if matches!(record.detail, Detail::Anime(_)) {
            anime = true;
            super::anime::recommendations::combine(
                tx,
                ids.get("tmdb").map(String::as_str),
                &mut links,
            )
            .await?;
            super::anime::seasons::activate(tx, &links).await?;
        }
        super::relations::attach(tx, id, &mut links).await?;
        if anime {
            super::anime::seasons::write(tx, &mut record, &links, &mut mapped).await?;
        }
        super::tvdb::fill_seasons(tx, &mut record, &mut links).await?;
        super::anime::publish_absolute(&record, &mut links);
        dedupe_credits(&mut links);
        save(tx, record, &links).await?;
        saved = true;
    }
    if super::served::ON && localized && saved {
        super::served::retire_und(tx, id).await?;
    }
    super::translations::apply(tx, &translations).await?;
    if anime && let Some(root) = ids.get("tmdb") {
        super::anime::seasons::withdraw(tx, root, &mapped).await?;
    }
    Ok(())
}

pub(crate) fn search_names(title: &str, aliases: &[String]) -> Vec<String> {
    std::iter::once(title)
        .chain(aliases.iter().map(String::as_str))
        .flat_map(|s| [s.trim().to_lowercase(), super::lookup::name_key(s)])
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

// Restore derived search keys in bounded pages without replaying providers
// or changing record revisions. A concurrent publication wins the race.
pub async fn reindex_names(pool: &PgPool) -> Result<u64> {
    if crate::archive::catalog_enabled() {
        return crate::archive::catalog::reindex_names(pool).await;
    }
    let mut after = (Uuid::nil(), String::new());
    let mut changed = 0;
    loop {
        type SearchRow = (Uuid, String, i64, String, Json<Vec<String>>, Vec<String>);
        let rows: Vec<SearchRow>=sqlx::query_as(
            "SELECT entity_id,language,revision,body->>'title',coalesce(body->'aliases','[]'::jsonb),names
             FROM projection WHERE (entity_id,language)>($1,$2) ORDER BY entity_id,language LIMIT 250")
            .bind(after.0).bind(&after.1).fetch_all(pool).await?;
        if rows.is_empty() {
            return Ok(changed);
        }
        for (id, lang, rev, title, Json(aliases), old) in rows {
            let names = search_names(&title, &aliases);
            if old != names {
                changed+=sqlx::query("UPDATE projection SET names=$1 WHERE entity_id=$2 AND language=$3 AND revision=$4")
                    .bind(names).bind(id).bind(&lang).bind(rev).execute(pool).await?.rows_affected();
            }
            after = (id, lang);
        }
    }
}

pub(super) async fn save(tx: &mut Tx<'_>, mut record: Record, links: &[Link]) -> Result<()> {
    let id = record.id;
    count(&mut record, links);
    let language = &record.language;
    let names = search_names(&record.title, &record.aliases);
    let revised: Option<i64> = if crate::archive::catalog_enabled() {
        crate::archive::catalog::publish(tx, &record, links, names).await?
    } else {
        sqlx::query_scalar(include_str!("save.sql"))
            .bind(id)
            .bind(language)
            .bind(Json(&record))
            .bind(Json(links))
            .bind(names)
            .fetch_optional(&mut **tx)
            .await?
    };
    if let Some(revision) = revised {
        change(tx, id, language, revision, "upsert", None).await?;
    }
    Ok(())
}

pub async fn rebuild(pool: &PgPool, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    // Reindex newly supported direct URL schemes from existing MusicBrainz facts.
    type MusicSource = (String, Option<Json<Facts>>, Option<Uuid>, Option<Vec<u8>>);
    let mb:Option<MusicSource>=sqlx::query_as(
        "SELECT kind,CASE WHEN archive_id IS NULL THEN document END,archive_id,archive_sha FROM source_record WHERE entity_id=$1 AND provider='musicbrainz' AND document IS NOT NULL
          AND external=document#>>'{ids,musicbrainz}'")
        .bind(id).fetch_optional(&mut *tx).await?;
    if let Some((kind, local, cold, hash)) = mb
        && let Some(facts) = source_facts(local, cold, hash).await?
    {
        let mut claims = facts.ids;
        claims.extend(super::music::crosswalks(&kind, &facts.links));
        music_claims(&mut tx, &kind, &mut claims).await?;
        ensure!(
            identify(&mut tx, &kind, &claims).await? == Some(id),
            "conflicting provider crosswalk"
        );
    }
    rebuild_locked(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct LocalText {
    value: String,
    language: String,
    source: String,
}

/// The title rule of a record whose own name a label would have replaced.
pub(super) const KEPT_NAME: &str = "provider_name";

/// A Wikidata label for music is a translation. It replaces the record's own
/// name only when that name is in another script than the language asked for.
pub(super) fn keeps_name(kind: &str, language: &str, name: &str, source: &str) -> bool {
    source == "wikidata"
        && matches!(kind, "artist" | "release_group" | "release" | "recording")
        && written_in(name, language)
}

fn written_in(name: &str, language: &str) -> bool {
    let script: &[(char, char)] = match language.split('-').next().unwrap_or_default() {
        "ja" => &[
            ('\u{3040}', '\u{30ff}'),
            ('\u{3400}', '\u{9fff}'),
            ('\u{ff66}', '\u{ff9f}'),
        ],
        "zh" => &[('\u{3400}', '\u{9fff}')],
        "ko" => &[('\u{1100}', '\u{11ff}'), ('\u{ac00}', '\u{d7af}')],
        "ru" | "uk" | "bg" | "sr" => &[('\u{400}', '\u{52f}')],
        "el" => &[('\u{370}', '\u{3ff}'), ('\u{1f00}', '\u{1fff}')],
        "he" => &[('\u{590}', '\u{5ff}')],
        "ar" | "fa" => &[('\u{600}', '\u{6ff}'), ('\u{750}', '\u{77f}')],
        "th" => &[('\u{e00}', '\u{e7f}')],
        "hi" => &[('\u{900}', '\u{97f}')],
        _ => &[
            ('A', '\u{2ff}'),
            ('\u{1e00}', '\u{1eff}'),
            ('\u{ff21}', '\u{ff5a}'),
        ],
    };
    name.chars()
        .filter(|c| c.is_alphabetic())
        .all(|c| script.iter().any(|(from, to)| (*from..=*to).contains(&c)))
}

#[derive(sqlx::FromRow)]
struct LocalEdition {
    revision: i64,
    body: Json<Record>,
    languages: Vec<String>,
    title: Option<Json<LocalText>>,
    overview: Option<Json<LocalText>>,
}

impl LocalEdition {
    fn select(self, language: &str) -> Edition {
        let Json(mut record) = self.body;
        // Keep the edition language as the stable revision key. Select
        // individual fields independently, never label a fallback as translated.
        for (field, selected) in [("title", self.title), ("overview", self.overview)] {
            let Some(Json(text)) = selected else { continue };
            if field == "title" {
                let kind = match record.detail {
                    Detail::Artist(_) => "artist",
                    Detail::ReleaseGroup(_) => "release_group",
                    Detail::Release(_) => "release",
                    Detail::Recording(_) => "recording",
                    _ => "",
                };
                if keeps_name(kind, language, &record.title, &text.source) {
                    if record.title != text.value {
                        record.aliases.push(text.value);
                        record.aliases.sort();
                        record.aliases.dedup();
                        // Changes the entity tag, so that readers holding the
                        // label fetch the record again.
                        if let Some(evidence) = record.evidence.get_mut("title") {
                            evidence.rule = KEPT_NAME.into();
                        }
                    }
                    continue;
                }
                if record.title != text.value {
                    record
                        .aliases
                        .push(std::mem::replace(&mut record.title, text.value));
                    record.aliases.retain(|v| v != &record.title);
                    record.aliases.sort();
                    record.aliases.dedup();
                }
            } else {
                record.overview = Some(text.value);
            }
            let rule = if text.language == language {
                "requested_locale"
            } else {
                "base_language"
            };
            record.evidence.insert(
                field.into(),
                Evidence {
                    source: text.source,
                    language: Some(text.language),
                    rule: rule.into(),
                },
            );
        }
        let available_languages = self
            .languages
            .iter()
            .filter_map(|s| match s.as_str() {
                "zh-Hans" | "zh-Hans-CN" => Some("zh-CN"),
                "zh-Hant" | "zh-Hant-TW" => Some("zh-TW"),
                "zh-Hans-SG" => Some("zh-SG"),
                "zh-Hant-HK" => Some("zh-HK"),
                _ => super::lookup::read_locale(Some(s)),
            })
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Edition {
            revision: self.revision,
            record,
            available_languages,
        }
    }
}

pub async fn read(pool: &PgPool, id: Uuid, language: &str) -> Result<Option<Edition>> {
    crate::archive::catalog::drain_record(pool, id).await?;
    published(pool, id, language).await
}

// Share the caller's connection when resolving conflicting identifiers. Do
// not check out another connection while holding the admission lock.
pub(super) async fn published<'a>(
    db: impl sqlx::PgExecutor<'a>,
    id: Uuid,
    language: &str,
) -> Result<Option<Edition>> {
    if crate::archive::catalog_enabled() {
        return crate::archive::catalog::edition(id, language)
            .await?
            .map(|row| decode_edition(&row, language))
            .transpose();
    }
    published_postgres(db, id, language).await
}

pub(super) fn decode_edition(
    row: &crate::archive::catalog::Row,
    language: &str,
) -> Result<Edition> {
    use crate::archive::catalog::localized_text;
    let body: Record = serde_json::from_str(&row.body)?;
    let variants: serde_json::Value = serde_json::from_str(&row.localized)?;
    let mut languages: Vec<_> = variants
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys().cloned())
        .collect();
    if row.language == "und"
        && localized_text(&variants, "en-US", "title").is_some_and(|t| t["value"] != body.title)
        && !variants
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .any(|v| v["title"]["value"] == body.title)
    {
        languages.push("und".to_owned());
    }
    let text = |field| -> Result<Option<Json<LocalText>>> {
        if row.language == language {
            return Ok(None);
        }
        Ok(localized_text(&variants, language, field)
            .map(serde_json::from_value)
            .transpose()?
            .map(Json))
    };
    Ok(LocalEdition {
        revision: row.revision,
        body: Json(body),
        languages,
        title: text("title")?,
        overview: text("overview")?,
    }
    .select(language))
}

async fn published_postgres<'a>(
    db: impl sqlx::PgExecutor<'a>,
    id: Uuid,
    language: &str,
) -> Result<Option<Edition>> {
    let row:Option<LocalEdition>=sqlx::query_as(
        "SELECT revision,body,ARRAY(
              SELECT jsonb_object_keys(localized)
              UNION ALL SELECT 'und' WHERE language='und'
                AND body->>'title' <> catalog_text(localized,'en-US','title')->>'value'
                AND NOT EXISTS(SELECT FROM jsonb_each(localized) t
                               WHERE t.value#>>'{title,value}'=body->>'title')
           ) AS languages,
           CASE WHEN language<>$2 THEN catalog_text(localized,$2,'title') END AS title,
           CASE WHEN language<>$2 THEN catalog_text(localized,$2,'overview') END AS overview
         FROM projection p JOIN entity e ON p.entity_id=e.id
         WHERE p.entity_id=$1 AND NOT e.retired AND e.redirect IS NULL
         ORDER BY (language=$2) DESC, (language='und') DESC, (language='en-US') DESC,language LIMIT 1")
        .bind(id).bind(language).fetch_optional(db).await?;
    Ok(row.map(|item| item.select(language)))
}

pub async fn explain(pool: &PgPool, id: Uuid, language: &str) -> Result<Option<Explanation>> {
    let Some(result) = read(pool, id, language).await? else {
        return Ok(None);
    };
    #[derive(sqlx::FromRow)]
    struct Observed {
        #[sqlx(flatten)]
        state: SourceState,
        archive_id: Option<Uuid>,
        archive_sha: Option<Vec<u8>>,
    }
    let rows: Vec<Observed>=sqlx::query_as(
        "SELECT provider,external,language,state,attempts,error_code,revision,adapter,
            coalesce(state='ready' AND fresh_until>now(),false) AS fresh,
            extract(epoch FROM checked_at)::bigint AS checked_at,
            coalesce(facts,document)->>'title' AS observed_title,coalesce(facts,document)->>'date' AS observed_date,
            deferred AND state='queued' AS deferred,CASE WHEN state IN ('queued','running') THEN extract(epoch FROM deadline)::bigint END AS deadline,encode(digest,'hex') AS digest,archive_id,archive_sha
         FROM source_record WHERE (entity_id=$1 OR ($3::text IS NOT NULL AND (
             (provider IN ('thexem','anidb','anilist','kitsu','mal')
               AND entity_id=(SELECT entity_id FROM claim WHERE kind='anime' AND scheme='tmdb' AND value=split_part($3,'/',1))
               AND (provider='thexem' OR split_part(external,'/',2)=$4))
             OR (provider='tmdb' AND kind='anime_season' AND external=split_part($3,'/',1)||'/1'))))
             AND language IN ($2,'und')
         UNION ALL SELECT provider,external,'und','imported',0,NULL,revision,1,true,extract(epoch FROM imported_at)::bigint,facts->>'title',facts->>'date',false,NULL::bigint,NULL,archive_id,archive_sha FROM imported_source WHERE entity_id=$1
         ORDER BY provider,language,external")
        .bind(id).bind(&result.record.language).bind(result.record.ids.get("thexem_order"))
        .bind(match &result.record.detail { Detail::AnimeSeason(season) => season.anidb_entry.as_deref(), _=>None }).fetch_all(pool).await?;
    let mut sources = Vec::with_capacity(rows.len());
    #[derive(serde::Deserialize)]
    struct Text {
        title: Option<String>,
        date: Option<String>,
    }
    let refs: Vec<_> = rows
        .iter()
        .filter(|_| crate::archive::catalog_enabled())
        .filter_map(|row| row.archive_id.zip(row.archive_sha.clone()))
        .collect();
    let mut docs = crate::archive::evidence::documents::<Text>(&refs).await?;
    for mut row in rows {
        if let Some(text) = row.archive_id.and_then(|id| docs.remove(&id)) {
            row.state.observed_title = text.title;
            row.state.observed_date = text.date;
        }
        sources.push(row.state);
    }
    Ok(Some(Explanation { result, sources }))
}
