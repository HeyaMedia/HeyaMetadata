//! Resolve metadata requests independently of the caller's transport.
mod plan;
mod sections;
use super::{anime_sources, flows, model::*};
use crate::{
    items,
    movies::{self, Admission, Outcome, SourceKey},
    sources,
};
use anyhow::Result;
use heya_metadata_api::LookupState as State;
pub use heya_metadata_api::{Decision, Discovery, Hints, Hit};
pub(super) use plan::{Plan, local_hits, plan};
pub use sections::primary;
pub(super) use sections::{automatic, section_key, valid_section};
use sqlx::{PgConnection, PgPool};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

/// The API's name for the kind of the item `i`.
macro_rules! api_kind {
    () => {
        "CASE i.kind::text
            WHEN 'show' THEN CASE WHEN EXISTS(SELECT FROM shows w WHERE w.item_id=i.id AND w.anime)
                THEN 'anime' ELSE 'tv' END
            WHEN 'album' THEN 'release_group' WHEN 'song' THEN 'recording' ELSE i.kind::text END"
    };
}

/// Kinds that a search without one looks through. Songs, releases and works
/// are far more than the rest and are searched only when named.
const GENERAL: [&str; 8] = [
    "movie",
    "show",
    "person",
    "company",
    "collection",
    "book",
    "artist",
    "album",
];
/// IDs that a search box can be given.
const SEARCHABLE: [&str; 6] = ["imdb", "tmdb", "tvdb", "musicbrainz", "isbn13", "asin"];

pub(crate) fn name_key(title: &str) -> String {
    title
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Items as search hits, in the order of `ids`.
pub(crate) async fn hits(conn: &mut PgConnection, ids: &[i32]) -> Result<Vec<Hit>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        musicbrainz: Option<Uuid>,
        kind: String,
        title: String,
        date: Option<String>,
        artist: Option<String>,
        duration_ms: Option<i64>,
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT i.uuid AS id,
            CASE WHEN EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id) THEN i.uuid
                 ELSE (SELECT CASE WHEN e.value ~ '^[0-9a-fA-F-]{36}$' THEN e.value::uuid END
                       FROM external_ids e WHERE e.item_id=i.id AND e.provider='musicbrainz' LIMIT 1)
            END AS musicbrainz,
            ",
        api_kind!(),
        " AS kind,i.title,i.date,
            (SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)
             FROM artist_credit_names n WHERE n.artist_credit_id=coalesce(
                (SELECT artist_credit_id FROM songs s WHERE s.item_id=i.id),
                (SELECT artist_credit_id FROM albums a WHERE a.item_id=i.id),
                (SELECT artist_credit_id FROM releases r WHERE r.item_id=i.id))) AS artist,
            (SELECT nullif(length_ms,-1)::bigint FROM songs s WHERE s.item_id=i.id) AS duration_ms
         FROM unnest($1::int[]) WITH ORDINALITY x(id,n) JOIN items i ON i.id=x.id ORDER BY x.n"
    ))
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Hit {
            id: Some(r.id),
            musicbrainz: r.musicbrainz,
            kind: r.kind,
            title: r.title,
            date: r.date,
            artist: r.artist,
            duration_ms: r.duration_ms,
            ..Default::default()
        })
        .collect())
}

/// What lookups need to know about an item.
pub(crate) struct Item {
    pub id: i32,
    pub uuid: Uuid,
    /// The kind of `items`.
    pub kind: String,
    /// The kind of the API.
    pub api_kind: String,
    pub ids: Claims,
    /// It has facts of its own, not only a name that something else mentions.
    pub published: bool,
    /// Grows with every change of the item.
    pub revision: i64,
}

/// The columns of `ItemRow`: all of an item in one trip to the database.
macro_rules! item_columns {
    () => {
        concat!(
            "SELECT i.id,i.uuid,i.kind::text AS kind,",
            api_kind!(),
            " AS api_kind,
             (extract(epoch from i.changed_at)*1000000)::bigint AS revision,
             EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
            crate::sources::has_answer!("s"),
            ") AS answered,
             EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id) AS mirrored,
             ARRAY(SELECT x.provider FROM external_ids x WHERE x.item_id=i.id
                 ORDER BY x.value DESC,x.provider) AS providers,
             ARRAY(SELECT x.value FROM external_ids x WHERE x.item_id=i.id
                 ORDER BY x.value DESC,x.provider) AS values
             FROM items i"
        )
    };
}

#[derive(sqlx::FromRow)]
struct ItemRow {
    id: i32,
    uuid: Uuid,
    kind: String,
    api_kind: String,
    revision: i64,
    answered: bool,
    mirrored: bool,
    providers: Vec<String>,
    values: Vec<String>,
}

impl From<ItemRow> for Item {
    fn from(row: ItemRow) -> Self {
        let mut ids: Claims = row.providers.into_iter().zip(row.values).collect();
        if row.mirrored && super::music::endpoint(&row.api_kind).is_some() {
            ids.insert("musicbrainz".into(), row.uuid.to_string());
        }
        Self {
            id: row.id,
            uuid: row.uuid,
            kind: row.kind,
            api_kind: row.api_kind,
            ids,
            published: row.answered || row.mirrored,
            revision: row.revision,
        }
    }
}

pub(crate) async fn item(conn: &mut PgConnection, id: i32) -> Result<Item> {
    let found: ItemRow = sqlx::query_as(concat!(item_columns!(), " WHERE i.id=$1"))
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(found.into())
}

/// The items of a kind that hold one of these IDs.
async fn owners(
    conn: &mut PgConnection,
    kind: &str,
    providers: &[&str],
    values: &[&str],
    mbid: Option<Uuid>,
) -> Result<Vec<Item>> {
    let found: Vec<ItemRow> = sqlx::query_as(concat!(
        item_columns!(),
        " WHERE i.id IN (
            SELECT e.item_id FROM unnest($2::text[],$3::text[]) w(p,v)
              JOIN external_ids e ON e.kind=$1::item_kind AND e.provider=w.p AND e.value=w.v
            UNION SELECT x.id FROM items x WHERE x.uuid=$4 AND x.kind=$1::item_kind)
          ORDER BY i.id"
    ))
    .bind(kind)
    .bind(providers)
    .bind(values)
    .bind(mbid)
    .fetch_all(conn)
    .await?;
    Ok(found.into_iter().map(Item::from).collect())
}

/// The item with `$1` as its public ID, or the one that it became part of.
const RECORD: &str = concat!(
    "WITH RECURSIVE moved(uuid,depth) AS (
        SELECT $1::uuid,0
        UNION ALL
        SELECT c.new_uuid,m.depth+1 FROM moved m
        JOIN item_merges c ON c.old_uuid=m.uuid WHERE m.depth<8
     ) ",
    item_columns!(),
    " WHERE i.id=(SELECT x.id FROM moved m JOIN items x ON x.uuid=m.uuid
         ORDER BY m.depth LIMIT 1)"
);

pub(crate) async fn record(conn: &mut PgConnection, uuid: Uuid) -> Result<Option<Item>> {
    let found: Option<ItemRow> = sqlx::query_as(RECORD)
        .bind(uuid)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.map(Item::from))
}

/// The same for a reader who waits for it.
pub(crate) async fn find(pool: &PgPool, uuid: Uuid) -> Result<Option<Item>> {
    let found: Option<ItemRow> = sqlx::query_as(RECORD)
        .bind(uuid)
        .fetch_optional(pool)
        .await?;
    Ok(found.map(Item::from))
}

// Only inspect the fixed local shortlist. A strong score still requires selection.
pub(super) async fn rank(hints: &Hints, pool: &PgPool, candidates: &mut [Hit]) -> Result<()> {
    if candidates.len() < 2 {
        return Ok(());
    }
    let ids: Vec<Uuid> = candidates.iter().filter_map(|h| h.id).collect();
    let ranks: std::collections::BTreeMap<Uuid, i32> = sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT i.uuid,
            (CASE WHEN $2::text IS NOT NULL AND EXISTS(SELECT FROM artist_credit_names n
                WHERE n.artist_credit_id=coalesce(s.artist_credit_id,al.artist_credit_id,r.artist_credit_id)
                  AND lower(n.name)=lower($2)) THEN 1 ELSE 0 END)
          + (CASE WHEN $3::text IS NOT NULL AND EXISTS(SELECT FROM credits c JOIN items p ON p.id=c.person_id
                WHERE c.item_id=i.id AND lower(p.title)=lower($3)) THEN 1 ELSE 0 END)
          + (CASE WHEN abs(s.length_ms-$4::bigint)<=2000 THEN 1 ELSE 0 END)
          + (CASE WHEN r.item_id IS NOT NULL AND (SELECT count(*) FROM tracks t
                WHERE t.release_id=i.id)=$5 THEN 1 ELSE 0 END)
         FROM items i LEFT JOIN songs s ON s.item_id=i.id LEFT JOIN albums al ON al.item_id=i.id
         LEFT JOIN releases r ON r.item_id=i.id WHERE i.uuid=ANY($1)",
    )
    .bind(ids)
    .bind(hints.artist.as_deref())
    .bind(hints.cast.as_deref())
    .bind(hints.duration_ms)
    .bind(hints.track_count.map(i64::from))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    candidates.sort_by_key(|h| {
        std::cmp::Reverse(
            h.id.and_then(|id| ranks.get(&id).copied())
                .unwrap_or_default(),
        )
    });
    Ok(())
}

pub use heya_metadata_api::locale;

/// "und" lets a reader see a provider's untagged original. Never send it
/// as a language preference to an upstream API.
pub fn read_locale(value: Option<&str>) -> Option<&'static str> {
    if value.is_some_and(|s| s.eq_ignore_ascii_case("und")) {
        Some("und")
    } else {
        locale(value)
    }
}

/// Our own items by name, title in any language or ID. Exact names first.
pub async fn search(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    // Titles in every language are searched; the answer names the main one.
    _language: &str,
    year: Option<i32>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Hit>> {
    find_named(pool, query, kind, year, limit, offset, true).await
}

/// Only the items that have exactly this name, a title or an ID like it.
pub(super) async fn named(
    pool: &PgPool,
    query: &str,
    kind: &str,
    year: Option<i32>,
    limit: i64,
) -> Result<Vec<Hit>> {
    find_named(pool, query, Some(kind), year, limit, 0, false).await
}

/// The search for the words of a name. An index holds one group of kinds, and
/// only a condition that spells the kinds out can use it.
fn by_words(kinds: &[&str]) -> String {
    let (own, other): (Vec<&str>, Vec<&str>) = kinds
        .iter()
        .partition(|k| matches!(**k, "artist" | "album" | "song" | "release"));
    let mut groups: Vec<Vec<&str>> = own.into_iter().map(|k| vec![k]).collect();
    if !other.is_empty() {
        groups.push(other);
    }
    groups
        .iter()
        .map(|group| {
            format!(
                " UNION ALL
                 (SELECT i.id,2 FROM items i
                  WHERE words(i.title) @@
                      plainto_tsquery('simple',array_to_string(tsvector_to_array(words($1)),' '))
                    AND i.kind IN ('{}')
                    AND ($3::text IS NULL OR left(i.date,4)=$3) LIMIT 500)",
                group.join("','")
            )
        })
        .collect()
}

/// Every way to read a query as an artist and an album, in either order.
fn artist_and_title(query: &str) -> (Vec<String>, Vec<String>) {
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|word| word.contains(char::is_alphanumeric))
        .collect();
    // Nobody types more, and each way costs a read.
    if words.len() > 12 {
        return Default::default();
    }
    (1..words.len())
        .flat_map(|at| {
            let (first, last) = (words[..at].join(" "), words[at..].join(" "));
            [(first.clone(), last.clone()), (last, first)]
        })
        .unzip()
}

/// The albums of an artist whose whole name is in the query, with the other
/// words in their title. That is as good as a title with all the words, which
/// covers often have, so votes decide between the two. It starts at the artist, because a word such as
/// "home" is in far more titles than anybody has albums.
fn by_artist() -> String {
    format!(
        " UNION ALL
         (WITH who AS MATERIALIZED (
             SELECT DISTINCT a.id,s.title,plainto_tsquery('simple',
                 array_to_string(tsvector_to_array(words(s.title)),' ')) AS words
             FROM unnest($8::text[],$9::text[]) s(artist,title)
             CROSS JOIN LATERAL (
                 SELECT i.id FROM items i WHERE i.kind='artist' AND fold(i.title)=fold(s.artist)
                 UNION
                 SELECT i.id FROM titles t JOIN items i ON i.id=t.item_id
                 WHERE fold(t.title)=fold(s.artist) AND i.kind='artist') a
             WHERE fold(s.artist)<>'' AND fold(s.title)<>''
               AND a.id NOT IN (SELECT id FROM items WHERE uuid='{}')
         ), theirs AS MATERIALIZED (
             SELECT DISTINCT al.item_id,w.title,w.words FROM who w
             JOIN artist_credit_names c ON c.artist_id=w.id
             JOIN albums al ON al.artist_credit_id=c.artist_credit_id
         )
         SELECT o.item_id,CASE WHEN fold(n.title)=fold(o.title) THEN 0 ELSE 2 END
         FROM theirs o CROSS JOIN LATERAL (
             SELECT i.title FROM items i WHERE i.id=o.item_id
             UNION ALL SELECT t.title FROM titles t WHERE t.item_id=o.item_id) n
         WHERE words(n.title) @@ o.words)",
        super::music::VARIOUS_ARTISTS
    )
}

async fn find_named(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    year: Option<i32>,
    limit: i64,
    offset: i64,
    words: bool,
) -> Result<Vec<Hit>> {
    let q = query.trim();
    if q.is_empty()
        || q.len() > 256
        || !(1..=100).contains(&limit)
        || !(0..=10000).contains(&offset)
    {
        return Ok(vec![]);
    }
    let kinds: Vec<&str> = match kind {
        Some(kind) if heya_metadata_api::KINDS.contains(&kind) => vec![items::kind(kind)],
        Some(_) => return Ok(vec![]),
        None => GENERAL.to_vec(),
    };
    // Among other kinds, albums by editions would push the artists away.
    let albums = words && kinds == ["album"];
    let (artists, titles) = if albums {
        artist_and_title(q)
    } else {
        Default::default()
    };
    let mut words = if words {
        by_words(&kinds)
    } else {
        String::new()
    };
    if !artists.is_empty() {
        words.push_str(&by_artist());
    }
    // Thousands of albums share a title such as "Live". Rank all of them, or
    // the known one can be missing. An album is as often known by a translated
    // title as by its own, and what many people know comes out in many editions.
    let (most, other_name, editions) = if albums {
        (
            5000,
            "0",
            "(SELECT count(*) FROM releases r WHERE r.album_id=i.id) DESC,",
        )
    } else {
        (500, "1", "")
    };
    // Every branch stops early, so that a common word stays cheap.
    let sql = format!(
        "WITH found AS (
            (SELECT i.id,0 AS rank FROM items i
             WHERE i.kind=ANY($2::text[]::item_kind[]) AND fold(i.title)=fold($1) AND fold($1)<>''
               AND ($3::text IS NULL OR left(i.date,4)=$3) LIMIT {most})
            UNION ALL
            (SELECT t.item_id,{other_name} FROM titles t JOIN items i ON i.id=t.item_id WHERE fold(t.title)=fold($1)
             AND fold($1)<>'' AND i.kind=ANY($2::text[]::item_kind[])
               AND ($3::text IS NULL OR left(i.date,4)=$3) LIMIT {most})
            UNION ALL
            (SELECT e.item_id,0 FROM external_ids e WHERE e.kind=ANY($2::text[]::item_kind[])
             AND e.provider=ANY($7) AND e.value=$1 LIMIT 20){words}
         )
         SELECT i.id,min(f.rank) FROM found f JOIN items i ON i.id=f.id
         WHERE ($3::text IS NULL OR left(i.date,4)=$3)
           AND ($4::text IS NULL OR $4=({}))
         GROUP BY i.id
         ORDER BY min(f.rank),i.votes DESC NULLS LAST,i.popularity DESC NULLS LAST,
             {editions}i.title,i.id
         LIMIT $5 OFFSET $6",
        api_kind!()
    );
    let rows: Vec<(i32, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        // Planned anew each time: a rare word and a common one need different plans.
        .persistent(false)
        .bind(q)
        .bind(kinds)
        .bind(year.map(|y| y.to_string()))
        // TV and anime share a kind of item.
        .bind(kind.filter(|k| matches!(*k, "tv" | "anime")))
        .bind(limit)
        .bind(offset)
        .bind(SEARCHABLE.as_slice())
        .bind(artists)
        .bind(titles)
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = pool.acquire().await?;
    let ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
    let mut found = hits(&mut conn, &ids).await?;
    for (hit, (_, rank)) in found.iter_mut().zip(&rows) {
        hit.exact = *rank < 2;
    }
    Ok(found)
}

pub fn positive(s: &str) -> bool {
    s.parse::<i64>().is_ok_and(|n| n > 0 && s == n.to_string())
}

pub async fn request(
    pool: &PgPool,
    ticket: crate::movies::Ticket,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
) -> Result<Decision> {
    let result = movies::admit(pool, ticket, key, owner, retry).await?;
    decision(pool, key, result).await
}
pub async fn decision(pool: &PgPool, key: &SourceKey, result: Admission) -> Result<Decision> {
    Ok(match result {
        Admission::Pending(r) => Decision {
            request_id: Some(r.request_id).filter(|id| !id.is_nil()),
            ..Decision::state("pending")
        },
        Admission::Fresh => {
            let mut conn = pool.acquire().await?;
            let item = sources::status(&mut conn, key)
                .await?
                .and_then(|s| s.item_id);
            match item {
                Some(id) => Decision::matched(self::item(&mut conn, id).await?.uuid),
                None => Decision::state("no_match"),
            }
        }
        Admission::Missing => Decision::state("no_match"),
        Admission::Paused => Decision::state("paused"),
        Admission::Full => Decision::state("full"),
        Admission::Failed => Decision::state("failed"),
        Admission::NotFailed => Decision::state("not_failed"),
    })
}

pub(super) fn valid_evidence(d: &Discovery) -> bool {
    // PostgreSQL text and JSONB reject NUL. Validate before any transport
    // reaches a database query, including the CLI and selected candidates.
    heya_metadata_api::KINDS.contains(&d.kind.as_str())
        && super::books::valid(d)
        && d.ids.len() <= 10
        && d.ids.iter().all(|(k, v)| {
            !k.trim().is_empty()
                && k.len() <= 32
                && !k.contains('\0')
                && !v.trim().is_empty()
                && v.len() <= 128
                && !v.contains('\0')
        })
        && d.query
            .as_deref()
            .is_none_or(|q| !q.trim().is_empty() && q.len() <= 256 && !q.contains('\0'))
        && d.hints.as_ref().is_none_or(|h| h.valid())
}

pub async fn discover(
    pool: &PgPool,
    ticket: crate::movies::Ticket,
    d: &Discovery,
) -> Result<Decision> {
    let Some(lang) = locale(d.language.as_deref()) else {
        return Ok(Decision::state("invalid"));
    };
    if !valid_evidence(d) {
        return Ok(Decision::state("invalid"));
    }
    // An internal request keeps no lookup.
    if ticket == crate::movies::Ticket::Internal {
        let local = local_hits(pool, d, lang).await?;
        return Ok(
            match plan(&mut *pool.acquire().await?, d, lang, local).await? {
                Plan::Ready(item) => Decision::matched(item.uuid),
                Plan::Select(candidates) => Decision {
                    candidates,
                    ..Decision::state("needs_selection")
                },
                Plan::Fetch(key) => request(pool, ticket, &key, None, false).await?,
                Plan::Invalid => Decision::state("invalid"),
                Plan::NoMatch => Decision::state("no_match"),
            },
        );
    }
    answer(pool, flows::discovery(pool, d, lang).await?).await
}

/// A lookup as the immediate endpoints answer it.
pub(super) async fn answer(pool: &PgPool, submission: flows::Submission) -> Result<Decision> {
    Ok(match submission {
        flows::Submission::Result(r) => match r.state {
            State::Pending => Decision {
                request_id: Some(r.request_id),
                ..Decision::state("pending")
            },
            State::Ready => match r.entity_id {
                Some(id) => {
                    super::enrichment::on_read(pool, id).await;
                    Decision::matched(id)
                }
                None => Decision::state("no_match"),
            },
            State::NeedsSelection => Decision {
                candidates: r.candidates,
                ..Decision::state("needs_selection")
            },
            State::NoMatch => Decision::state("no_match"),
            State::Failed => Decision::state("failed"),
        },
        flows::Submission::Full => Decision::state("full"),
        flows::Submission::Paused => Decision::state("paused"),
        _ => Decision::state("invalid"),
    })
}

/// Take the candidate that a client picked. Its token is the item's ID.
pub async fn select(pool: &PgPool, ticket: crate::movies::Ticket, token: Uuid) -> Result<Decision> {
    let found = record(&mut *pool.acquire().await?, token).await?;
    let Some(found) = found else {
        return Ok(Decision::state("not_found"));
    };
    if found.published {
        super::enrichment::on_read(pool, found.uuid).await;
        return Ok(Decision::matched(found.uuid));
    }
    ensure_section(pool, ticket, found.uuid, "en-US", "detail", false).await
}

/// The source for a scoped anime entry, from the series' kept mapping.
async fn scoped(conn: &mut PgConnection, item: &Item, section: &str) -> Result<Option<SourceKey>> {
    let Some(tvdb) = item.ids.get("tvdb") else {
        return Ok(None);
    };
    let lists = SourceKey::new("anime_lists", "anime", tvdb, "und");
    let Some(status) = sources::status(conn, &lists).await? else {
        return Ok(None);
    };
    let Some(body) = sources::body(conn, status.id).await? else {
        return Ok(None);
    };
    let Outcome::Found(payload) = movies::answered(&body, &lists) else {
        return Ok(None);
    };
    Ok(anime_sources::scoped(&payload.facts, tvdb, section))
}

pub async fn ensure_section(
    pool: &PgPool,
    ticket: crate::movies::Ticket,
    id: Uuid,
    lang: &str,
    section: &str,
    retry: bool,
) -> Result<Decision> {
    let mut conn = pool.acquire().await?;
    let Some(item) = record(&mut conn, id).await? else {
        return Ok(Decision::state("not_found"));
    };
    let id = item.uuid;
    let kind = item.api_kind.as_str();
    // A name that something else mentions is fetched whole, whatever was asked.
    if !item.published {
        if section != "detail" || retry {
            return Ok(Decision::state("not_found"));
        }
        drop(conn);
        return Ok(match primary(kind, &item.ids, lang) {
            Some(key) => request(pool, ticket, &key, Some(id), false).await?,
            None => Decision::state("not_found"),
        });
    }
    let key = match section {
        wanted if kind == "anime" && wanted.contains(':') => {
            scoped(&mut conn, &item, wanted).await?
        }
        _ => section_key(kind, &item.ids, lang, section),
    };
    drop(conn);
    match key {
        None => Ok(Decision::state("invalid")),
        // Our copy of MusicBrainz already has all that it can give.
        Some(key) if key.provider == "musicbrainz" => Ok(Decision::matched(id)),
        Some(key) => request(pool, ticket, &key, Some(id), retry).await,
    }
}

/// Ask for the records of a bulk page that are only names so far.
pub(crate) async fn enqueue_missing(
    pool: &PgPool,
    ticket: crate::movies::Ticket,
    roots: &[Uuid],
    page: &mut heya_metadata_api::CatalogBulkPage,
) -> Result<()> {
    let missing: Vec<Uuid> = page
        .unavailable
        .iter()
        .copied()
        .filter(|id| roots.contains(id))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    // Most of these are IDs that we do not have at all. One statement drops
    // them; `ensure_section` would ask about each.
    let missing: Vec<Uuid> = sqlx::query_scalar(
        "SELECT w.id FROM unnest($1::uuid[]) WITH ORDINALITY w(id,n)
         WHERE EXISTS(SELECT FROM items i WHERE i.uuid=w.id)
            OR EXISTS(SELECT FROM changes c WHERE c.item_uuid=w.id AND c.action='merged')
         ORDER BY w.n",
    )
    .bind(&missing)
    .fetch_all(pool)
    .await?;
    for id in missing {
        let decision = ensure_section(pool, ticket, id, "en-US", "detail", false).await?;
        match (decision.state.as_str(), decision.request_id) {
            ("pending", Some(receipt)) => {
                page.pending.insert(id, receipt);
            }
            ("full" | "paused", _) => page.busy.push(id),
            _ => continue,
        }
        page.unavailable.retain(|other| *other != id);
    }
    Ok(())
}
