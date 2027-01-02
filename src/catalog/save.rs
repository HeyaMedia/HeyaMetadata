//! Turn what one answer says into rows. A provider writes only its own rows,
//! and only those that differ. The chosen values of the item are picked again
//! when something changed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use sqlx::{PgConnection, Postgres, Transaction};

use super::model::*;
use crate::{items, terms};

type Tx<'a> = Transaction<'a, Postgres>;

/// Whom to believe when providers differ, best first. Every chosen value of an
/// item follows this order, when it is stored and when it is read.
pub(super) const TRUST: &[&str] = &[
    "musicbrainz",
    "tmdb",
    "tvmaze",
    "anidb",
    "anilist",
    "anime_lists",
    "apple",
    "coverart",
    "deezer",
    "discogs",
    "fanart",
    "kitsu",
    "lastfm",
    "lrclib",
    "mal",
    "omdb",
    "openopus",
    "spotify",
    "thexem",
    "tidal",
    "tvdb",
    "wikidata",
    "youtube",
];

/// Kinds of picture, the one that stands for an item first.
/// Sources that only fill a gap. Their text or picture never leads a record
/// that has one from elsewhere, whatever its language or kind.
pub(super) const BEHIND: &[&str] = &["audiodb", "genius", "wikipedia"];
pub(super) const PICTURES: &[&str] = &[
    "poster",
    "cover",
    "front",
    "profile",
    "photo",
    "entry_poster",
    "movieposter",
    "tvposter",
    "artistthumb",
    "thumb",
    "still",
    "backdrop",
    "background",
    "banner",
    "logo",
];

fn english(language: &str) -> bool {
    language == "und" || language == "en" || language.starts_with("en-")
}

/// A date as `items.date` takes it.
fn day(value: Option<&str>) -> Option<String> {
    let value = value?.split(['T', ' ']).next()?;
    let parts: Vec<&str> = value.split('-').collect();
    let digits = |part: &str, len| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    let good = !parts.is_empty()
        && parts.len() <= 3
        && digits(parts[0], 4)
        && parts[1..].iter().all(|p| digits(p, 2) && *p != "00");
    good.then(|| value.to_owned())
}

async fn term(conn: &mut PgConnection, family: &str, code: &str) -> Result<i16> {
    terms::id(conn, family, code, code).await
}

/// Terms of codes in the order of the provider, or None for an empty list.
async fn codes(
    conn: &mut PgConnection,
    family: &str,
    codes: &[String],
) -> Result<Option<Vec<i16>>> {
    let mut found = Vec::new();
    for code in codes.iter().filter(|c| !c.trim().is_empty()) {
        let id = term(conn, family, code).await?;
        if !found.contains(&id) {
            found.push(id);
        }
    }
    Ok((!found.is_empty()).then_some(found))
}

async fn optional(
    conn: &mut PgConnection,
    family: &str,
    code: Option<&str>,
) -> Result<Option<i16>> {
    match code.filter(|c| !c.trim().is_empty()) {
        Some(code) => Ok(Some(term(conn, family, code).await?)),
        None => Ok(None),
    }
}

/// The terms of language tags. `und` and no tag mean no language.
pub(super) async fn languages<'a>(
    conn: &mut PgConnection,
    tags: impl Iterator<Item = &'a str>,
) -> Result<HashMap<&'a str, i16>> {
    let mut found = HashMap::new();
    for tag in tags.collect::<BTreeSet<_>>() {
        if !tag.is_empty() && tag != "und" {
            found.insert(tag, term(conn, "language", tag).await?);
        }
    }
    Ok(found)
}

/// What is known about the item before the answer is stored.
struct Subject<'a> {
    id: i32,
    kind: String,
    provider: &'a str,
    language: &'a str,
    /// MusicBrainz has the record, so its names and facts are kept.
    music: bool,
    /// No better provider has named the item.
    leads: bool,
    /// The answer may remove what its provider said before.
    full: bool,
    saved: Chosen,
}

/// The values of `items` that an answer can state, as they are saved.
#[derive(Default, sqlx::FromRow)]
struct Chosen {
    title: String,
    date: Option<String>,
    popularity: Option<f32>,
    sort_title: Option<String>,
    disambiguation: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Before {
    kind: String,
    music: bool,
    better: bool,
    #[sqlx(flatten)]
    saved: Chosen,
}

/// Store one answer. Returns whether anything changed.
pub(crate) async fn save(
    tx: &mut Tx<'_>,
    source_id: i32,
    item_id: i32,
    provider: &str,
    language: &str,
    facts: &Facts,
) -> Result<bool> {
    // MusicBrainz is applied from its own files.
    if provider == "musicbrainz" {
        return Ok(false);
    }
    let item_id = super::proof::musicbrainz(tx, item_id, facts).await?;
    let before: Before = sqlx::query_as(
        "SELECT kind::text AS kind,
            EXISTS (SELECT FROM musicbrainz_records WHERE item_id=$1) AS music,
            EXISTS (SELECT FROM titles WHERE item_id=$1 AND type='main'
              AND coalesce(array_position($2,provider),99)<coalesce(array_position($2,$3),99))
              AS better,
            title,date,popularity,sort_title,disambiguation
         FROM items WHERE id=$1",
    )
    .bind(item_id)
    .bind(TRUST)
    .bind(provider)
    .fetch_one(&mut **tx)
    .await?;
    let item = Subject {
        id: item_id,
        kind: before.kind,
        provider,
        language,
        music: before.music,
        leads: !before.music && !before.better,
        full: english(language),
        saved: before.saved,
    };

    let mut written = if provider == "tmdb"
        && item.kind == "episode"
        && super::crosswalk::contradicted(tx, item_id, facts).await?
    {
        // TMDB users enter these by hand.
        let mut ids = facts.ids.clone();
        ids.remove("tvdb");
        external_ids(tx, &item, &ids).await?
    } else {
        if provider == "tmdb"
            && item.kind == "episode"
            && let Some(id) = facts.ids.get("tvdb")
        {
            super::agreed::give_way(tx, item_id, id).await?;
        }
        external_ids(tx, &item, &facts.ids).await?
    };
    // A show can hold several entries, each with an answer of its own.
    let siblings = super::anime_sources::siblings(tx, source_id, item_id).await?;
    written += titles(tx, &item, facts).await?;
    if let Some(siblings) = &siblings {
        written += entry_names(tx, &item, facts.links.iter().chain(siblings)).await?;
    }
    written += descriptions(tx, &item, facts).await?;
    written += ratings(tx, &item, &facts.ratings).await?;
    written += artwork(tx, &item, &facts.artwork).await?;
    written += genres(tx, &item, facts).await?;
    written += websites(tx, &item, facts).await?;
    written += videos(tx, &item, &facts.links).await?;
    written += details(tx, &item, facts).await?;
    written += links(tx, &item, facts, &siblings.unwrap_or_default()).await?;
    written += translated(tx, language, &facts.links).await?;
    if provider == "tmdb" && item.kind == "episode" && facts.ids.contains_key("tvdb") {
        written += super::aired::number(tx, item_id).await?;
    }
    if provider == "tvdb" && item.kind == "show" {
        written += aired_seasons(tx, &item, &facts.links).await?;
    }
    if provider == "tvdb" {
        super::translations::following(tx, source_id, item_id, facts).await?;
    }
    if item.kind == "season" || item.kind == "show" {
        // TheXEM and TVDB place what another provider numbers.
        let show: Option<i32> = if item.kind == "show" {
            Some(item_id)
        } else {
            sqlx::query_scalar("SELECT show_id FROM seasons WHERE item_id=$1")
                .bind(item_id)
                .fetch_optional(&mut **tx)
                .await?
        };
        if let Some(show) = show
            && (matches!(provider, "thexem" | "kitsu" | "anime_lists")
                || facts.links.iter().any(|l| l.relation == "episode"))
        {
            written += super::anime::seasons::place(tx, show, facts, provider).await?;
        }
        if let Some(show) = show
            && matches!(provider, "tmdb" | "tvdb")
        {
            let filled = super::aired::fill(tx, show, source_id).await?;
            if filled > 0 {
                // TheXEM finds an episode by the TVDB number that it now has.
                written += super::anime::seasons::place(tx, show, facts, provider).await?;
            }
            written += filled;
        }
    }
    if let Some(watch) = &facts.watch {
        written += watch_offers(tx, &item, watch).await?;
    }
    written += album_covers(tx, &item, &facts.album_covers).await?;
    written += chosen(tx, &item, facts).await?;
    if written == 0 {
        return Ok(false);
    }
    choose(tx, &[item_id]).await?;
    items::changed(tx, item_id).await?;
    Ok(true)
}

async fn external_ids(tx: &mut Tx<'_>, item: &Subject<'_>, ids: &Claims) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    // An ID that another item of this kind holds stays there. A film or series
    // has one number at TMDB, and only TMDB itself names another: in the other
    // databases people type it by hand.
    Ok(sqlx::query(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT $1,$2::item_kind,w.p,w.v FROM unnest($3::text[],$4::text[]) w(p,v)
         WHERE w.p<>'tmdb' OR $5='tmdb' OR $2::item_kind NOT IN ('movie','show')
            OR NOT EXISTS (SELECT FROM external_ids x
                WHERE x.item_id=$1 AND x.kind=$2::item_kind AND x.provider='tmdb')
         ON CONFLICT DO NOTHING",
    )
    .bind(item.id)
    .bind(&item.kind)
    .bind(ids.keys().collect::<Vec<_>>())
    .bind(ids.values().collect::<Vec<_>>())
    .bind(item.provider)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

fn original_language(detail: Option<&Detail>) -> Option<&str> {
    match detail? {
        Detail::Movie(f) => f.original_language.as_deref(),
        Detail::Tv(s) | Detail::Anime(s) => s.original_language.as_deref(),
        _ => None,
    }
}

async fn titles(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    let original = original_language(facts.detail.as_ref()).unwrap_or_default();
    // (language, type, title)
    let mut wanted = Vec::<(&str, &str, &str)>::new();
    let mut seen = BTreeSet::new();
    let all = facts
        .title
        .iter()
        .map(|t| (item.language, "main", t.as_str()))
        .chain(
            facts
                .original_title
                .iter()
                .map(|t| (original, "original", t.as_str())),
        )
        .chain(
            facts
                .titles
                .iter()
                .map(|(tag, t)| (tag.as_str(), "translation", t.as_str())),
        )
        .chain(facts.aliases.iter().map(|t| ("", "alias", t.as_str())));
    for (tag, kind, title) in all {
        let tag = if tag == "und" { "" } else { tag };
        // An alias adds nothing when a typed row already has the name.
        if title.trim().is_empty() || (kind == "alias" && seen.contains(title)) {
            continue;
        }
        seen.insert(title);
        wanted.push((tag, kind, title));
    }
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return Ok(0);
    }
    let known = languages(tx, wanted.iter().map(|w| w.0).chain([item.language])).await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::int2[],$4::text[],$5::text[])
             WITH ORDINALITY w(language_id,type,title,n)
         ), del AS (
           DELETE FROM titles t WHERE $6 AND t.item_id=$1 AND t.provider=$2
             AND t.type IN (SELECT type FROM want)
             AND (t.type<>'main' OR t.language_id IS NOT DISTINCT FROM $7)
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=t.type AND w.title=t.title
               AND w.language_id IS NOT DISTINCT FROM t.language_id)
           RETURNING 1
         ), ins AS (
           INSERT INTO titles(item_id,language_id,position,is_primary,provider,type,title)
           SELECT $1,w.language_id,least(w.n,32000),w.type IN ('main','translation'),$2,w.type,w.title
           FROM want w WHERE NOT EXISTS (SELECT FROM titles t WHERE t.item_id=$1
             AND t.provider=$2 AND t.type=w.type AND t.title=w.title
             AND t.language_id IS NOT DISTINCT FROM w.language_id)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(
        wanted
            .iter()
            .map(|w| known.get(w.0).copied())
            .collect::<Vec<_>>(),
    )
    .bind(wanted.iter().map(|w| w.1).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.2).collect::<Vec<_>>())
    .bind(item.full)
    .bind(known.get(item.language).copied())
    .fetch_one(&mut **tx)
    .await?;
    let mut changed = changed as u64;
    // MusicBrainz replaces the date of the release itself, and may have none.
    if item.kind == "release"
        && let Some(date) = day(facts.date.as_deref())
    {
        changed += sqlx::query(
            "UPDATE titles SET begin_date=$3 WHERE item_id=$1 AND provider=$2
               AND type='main' AND begin_date IS DISTINCT FROM $3",
        )
        .bind(item.id)
        .bind(item.provider)
        .bind(date)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    Ok(changed)
}

async fn descriptions(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    let kind = if matches!(item.kind.as_str(), "person" | "artist") {
        "biography"
    } else {
        "overview"
    };
    let mut wanted = BTreeMap::<(&str, &str), &str>::new();
    for (tag, text) in &facts.descriptions {
        if !text.trim().is_empty() {
            wanted.insert((kind, tag), text);
        }
    }
    if let Some(Detail::Movie(film)) = &facts.detail
        && let Some(tagline) = &film.tagline
    {
        wanted.insert(("tagline", item.language), tagline);
    }
    if wanted.is_empty() {
        return Ok(0);
    }
    let known = languages(tx, wanted.keys().map(|k| k.1)).await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::int2[],$4::text[],$5::text[]) w(language_id,type,text)
         ), del AS (
           DELETE FROM descriptions d WHERE $6 AND d.item_id=$1 AND d.provider=$2
             AND d.type IN (SELECT type FROM want)
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=d.type
               AND w.language_id IS NOT DISTINCT FROM d.language_id)
           RETURNING 1
         ), up AS (
           INSERT INTO descriptions(item_id,language_id,provider,type,text)
           SELECT $1,language_id,$2,type,text FROM want w
           WHERE NOT EXISTS (SELECT FROM descriptions d WHERE d.item_id=$1 AND d.provider=$2
             AND d.type=w.type AND d.language_id IS NOT DISTINCT FROM w.language_id
             AND d.text=w.text)
           ON CONFLICT (item_id,provider,type,language_id) DO UPDATE SET text=excluded.text
             WHERE descriptions.text<>excluded.text
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(
        wanted
            .keys()
            .map(|k| known.get(k.1).copied())
            .collect::<Vec<_>>(),
    )
    .bind(wanted.keys().map(|k| k.0).collect::<Vec<_>>())
    .bind(wanted.values().copied().collect::<Vec<_>>())
    .bind(item.full)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

async fn ratings(tx: &mut Tx<'_>, item: &Subject<'_>, ratings: &[Rating]) -> Result<u64> {
    let wanted: BTreeMap<&str, &Rating> = ratings
        .iter()
        .filter(|r| r.scale > 0.0 && r.value.is_finite())
        .map(|r| (r.system.as_str(), r))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::text[],$4::real[],$5::real[],$6::int[]) w(site,value,scale,votes)
         ), del AS (
           DELETE FROM ratings WHERE item_id=$1 AND provider=$2
             AND site NOT IN (SELECT site FROM want) RETURNING 1
         ), up AS (
           INSERT INTO ratings(item_id,provider,site,value,scale,votes)
           SELECT $1,$2,site,value,scale,votes FROM want w
           WHERE NOT EXISTS (SELECT FROM ratings r WHERE r.item_id=$1 AND r.provider=$2
             AND r.site=w.site
             AND (r.value,r.scale,r.votes) IS NOT DISTINCT FROM (w.value,w.scale,w.votes))
           ON CONFLICT (item_id,provider,site) DO UPDATE
             SET value=excluded.value,scale=excluded.scale,votes=excluded.votes
             WHERE (ratings.value,ratings.scale,ratings.votes)
               IS DISTINCT FROM (excluded.value,excluded.scale,excluded.votes)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(wanted.keys().copied().collect::<Vec<_>>())
    .bind(wanted.values().map(|r| r.value as f32).collect::<Vec<_>>())
    .bind(wanted.values().map(|r| r.scale as f32).collect::<Vec<_>>())
    .bind(
        wanted
            .values()
            .map(|r| r.votes.map(|v| v.min(i32::MAX as u64) as i32))
            .collect::<Vec<_>>(),
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Every anime entry of a series gives its poster to the one item, so no entry's
/// answer may delete the others'. A poster that an entry replaced stays too:
/// the links that would say so are saved after the pictures.
async fn artwork(tx: &mut Tx<'_>, item: &Subject<'_>, images: &[Image]) -> Result<u64> {
    let mut seen = BTreeSet::new();
    let wanted: Vec<&Image> = images
        .iter()
        .filter(|i| seen.insert((&i.category, &i.path)))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let known = languages(tx, wanted.iter().filter_map(|i| i.language.as_deref())).await?;
    let size = |v: Option<u32>| v.map(|v| v.min(i32::MAX as u32) as i32);
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::text[],$4::text[],$5::text[],$6::int2[],$7::int[],$8::int[],$9::int[],
               $11::int[],$12::real[])
             WITH ORDINALITY w(type,url,thumbnail,language_id,width,height,likes,votes,score,n)
         ), del AS (
           DELETE FROM artwork a WHERE $10 AND a.item_id=$1 AND a.provider=$2
             AND a.type IN (SELECT type FROM want) AND a.type<>'entry_poster'
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=a.type AND w.url=a.url) RETURNING 1
         ), up AS (
           INSERT INTO artwork(item_id,provider,type,url,thumbnail_url,language_id,width,height,likes,votes,score,position)
           SELECT $1,$2,type,url,thumbnail,language_id,width,height,likes,votes,score,n FROM want w
           WHERE NOT EXISTS (SELECT FROM artwork a WHERE a.item_id=$1 AND a.provider=$2
             AND a.type=w.type AND a.url=w.url
             AND (a.thumbnail_url,a.language_id,a.width,a.height,a.likes)
               IS NOT DISTINCT FROM (w.thumbnail,w.language_id,w.width,w.height,w.likes)
             AND (w.votes IS NULL OR (a.votes,a.score) IS NOT DISTINCT FROM (w.votes,w.score)))
           ON CONFLICT (item_id,provider,type,url) DO UPDATE SET
             thumbnail_url=excluded.thumbnail_url,language_id=excluded.language_id,
             width=excluded.width,height=excluded.height,likes=excluded.likes,
             -- The place decides between equal pictures. New votes alone, which
             -- change often, do not move one.
             position=CASE WHEN (artwork.thumbnail_url,artwork.language_id,artwork.width,
                 artwork.height,artwork.likes) IS DISTINCT FROM (excluded.thumbnail_url,
                 excluded.language_id,excluded.width,excluded.height,excluded.likes)
               THEN excluded.position ELSE artwork.position END,
             -- An answer that names a picture without its votes keeps them.
             votes=coalesce(excluded.votes,artwork.votes),score=coalesce(excluded.score,artwork.score)
             WHERE (artwork.thumbnail_url,artwork.language_id,artwork.width,artwork.height,artwork.likes)
               IS DISTINCT FROM (excluded.thumbnail_url,excluded.language_id,excluded.width,
                 excluded.height,excluded.likes)
               OR excluded.votes IS NOT NULL
                 AND (artwork.votes,artwork.score) IS DISTINCT FROM (excluded.votes,excluded.score)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(wanted.iter().map(|i| &i.category).collect::<Vec<_>>())
    .bind(wanted.iter().map(|i| &i.path).collect::<Vec<_>>())
    .bind(
        wanted
            .iter()
            .map(|i| i.thumbnail.as_deref())
            .collect::<Vec<_>>(),
    )
    .bind(
        wanted
            .iter()
            .map(|i| i.language.as_deref().and_then(|l| known.get(l).copied()))
            .collect::<Vec<_>>(),
    )
    .bind(wanted.iter().map(|i| size(i.width)).collect::<Vec<_>>())
    .bind(wanted.iter().map(|i| size(i.height)).collect::<Vec<_>>())
    .bind(wanted.iter().map(|i| size(i.likes)).collect::<Vec<_>>())
    .bind(item.full)
    .bind(wanted.iter().map(|i| size(i.votes)).collect::<Vec<_>>())
    .bind(
        wanted
            .iter()
            .map(|i| i.score.map(|s| s as f32))
            .collect::<Vec<_>>(),
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Covers that an artist's answer has for albums, found by their MusicBrainz ID.
async fn album_covers(
    tx: &mut Tx<'_>,
    item: &Subject<'_>,
    covers: &BTreeMap<String, Image>,
) -> Result<u64> {
    if covers.is_empty() {
        return Ok(0);
    }
    let albums: Vec<i32> = sqlx::query_scalar(
        "WITH added AS (
           INSERT INTO artwork(item_id,provider,type,url,likes)
           SELECT i.id,$1,'cover',w.url,w.likes
           FROM unnest($2::text[],$3::text[],$4::int[]) w(mbid,url,likes)
           JOIN items i ON i.uuid=w.mbid::uuid AND i.kind='album'
           ON CONFLICT (item_id,provider,type,url) DO NOTHING RETURNING item_id
         ) SELECT item_id FROM added",
    )
    .bind(item.provider)
    .bind(
        covers
            .keys()
            .filter(|k| uuid::Uuid::parse_str(k).is_ok())
            .collect::<Vec<_>>(),
    )
    .bind(
        covers
            .iter()
            .filter(|c| uuid::Uuid::parse_str(c.0).is_ok())
            .map(|c| &c.1.path)
            .collect::<Vec<_>>(),
    )
    .bind(
        covers
            .iter()
            .filter(|c| uuid::Uuid::parse_str(c.0).is_ok())
            .map(|c| c.1.likes.map(|l| l as i32))
            .collect::<Vec<_>>(),
    )
    .fetch_all(&mut **tx)
    .await?;
    if !albums.is_empty() {
        choose(tx, &albums).await?;
        items::changed_many(tx, &albums).await?;
    }
    Ok(albums.len() as u64)
}

/// Genres and keywords of an answer, each once, by type and name.
fn genre_names(facts: &Facts) -> (Vec<&str>, Vec<&str>) {
    let keywords = match &facts.detail {
        Some(Detail::Movie(f)) => f.keywords.as_slice(),
        Some(Detail::Tv(s) | Detail::Anime(s)) => s.keywords.as_slice(),
        _ => &[],
    };
    let mut seen = BTreeSet::new();
    facts
        .genres
        .iter()
        .map(|g| ("genre", g.as_str()))
        .chain(keywords.iter().map(|k| ("keyword", k.as_str())))
        .filter(|pair| !pair.1.trim().is_empty() && seen.insert(*pair))
        .unzip()
}

pub(super) async fn new_genres(
    conn: impl sqlx::PgExecutor<'_>,
    types: &[&str],
    names: &[&str],
) -> Result<()> {
    sqlx::query(
        "INSERT INTO genres(type,name)
         SELECT w.t,w.n FROM unnest($1::text[],$2::text[]) w(t,n)
         WHERE NOT EXISTS (SELECT FROM genre_names g WHERE g.type=w.t AND g.name=w.n)
           AND NOT EXISTS (SELECT FROM genres g WHERE g.type=w.t AND g.name=w.n AND g.note IS NULL)
         ORDER BY 1,2 ON CONFLICT DO NOTHING",
    )
    .bind(types)
    .bind(names)
    .execute(conn)
    .await?;
    Ok(())
}

/// Add what many answers share, before the transaction of `save`: genres, jobs,
/// people, companies, collections and movies. Inside it, answers saved at the
/// same time would wait for each other until the whole record is written.
pub(crate) async fn prepare(pool: &sqlx::PgPool, provider: &str, facts: &Facts) -> Result<()> {
    if provider == "musicbrainz" {
        return Ok(());
    }
    let (types, names) = genre_names(facts);
    if !types.is_empty() {
        new_genres(pool, &types, &names).await?;
    }
    let jobs: BTreeSet<&str> = facts
        .links
        .iter()
        .filter(|l| l.target.as_ref().is_some_and(|t| t.kind == "person"))
        .filter_map(|l| l.role.as_deref())
        .collect();
    let mut conn = pool.acquire().await?;
    for job in jobs {
        term(&mut conn, "job", job).await?;
    }
    drop(conn);
    for kind in ["person", "company", "collection", "movie"] {
        let links: Vec<&Link> = facts
            .links
            .iter()
            .filter(|l| {
                l.target
                    .as_ref()
                    .is_some_and(|t| items::kind(&t.kind) == kind)
            })
            .collect();
        if !links.is_empty() {
            let mut tx = pool.begin().await?;
            mention(&mut tx, provider, kind, &links).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn genres(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    let (types, names) = genre_names(facts);
    if types.is_empty() {
        return Ok(0);
    }
    new_genres(&mut **tx, &types, &names).await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT coalesce(a.genre_id,g.id) AS genre_id,min(w.n) AS n
           FROM unnest($3::text[],$4::text[]) WITH ORDINALITY w(t,name,n)
           LEFT JOIN genre_names a ON a.type=w.t AND a.name=w.name
           LEFT JOIN genres g ON g.type=w.t AND g.name=w.name AND g.note IS NULL
           WHERE coalesce(a.genre_id,g.id) IS NOT NULL GROUP BY 1
         ), del AS (
           DELETE FROM item_genres i USING genres g WHERE $5 AND i.item_id=$1 AND i.provider=$2
             AND g.id=i.genre_id AND g.type=ANY($3)
             AND i.genre_id NOT IN (SELECT genre_id FROM want) RETURNING 1
         ), ins AS (
           INSERT INTO item_genres(item_id,genre_id,provider,position)
           SELECT $1,genre_id,$2,least(n,32000) FROM want
           ON CONFLICT DO NOTHING RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(&types)
    .bind(&names)
    .bind(item.full)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

async fn websites(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    let homepage = match &facts.detail {
        Some(Detail::Movie(f)) => f.homepage.as_deref(),
        Some(Detail::Tv(s) | Detail::Anime(s)) => s.homepage.as_deref(),
        Some(Detail::Person(p)) => p.homepage.as_deref(),
        _ => None,
    };
    let wanted: BTreeSet<(&str, &str)> = homepage
        .into_iter()
        .map(|url| ("home page", url))
        .chain(
            facts
                .links
                .iter()
                .filter(|l| l.relation == "url")
                .map(|l| (l.role.as_deref().unwrap_or("url"), l.title.as_str())),
        )
        .filter(|w| w.1.starts_with("http"))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (SELECT * FROM unnest($3::text[],$4::text[]) w(type,url)),
         del AS (
           DELETE FROM websites s WHERE $5 AND s.item_id=$1 AND s.provider=$2
             AND NOT EXISTS (SELECT FROM want w WHERE w.type=s.type AND w.url=s.url) RETURNING 1
         ), ins AS (
           INSERT INTO websites(item_id,provider,type,url) SELECT $1,$2,type,url FROM want
           ON CONFLICT DO NOTHING RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(wanted.iter().map(|w| w.0).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.1).collect::<Vec<_>>())
    .bind(item.full)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

async fn videos(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[Link]) -> Result<u64> {
    let wanted: BTreeMap<(&str, &str), &Link> = links
        .iter()
        .filter(|l| l.relation == "video")
        .filter_map(|l| {
            let target = l.target.as_ref()?;
            Some(((target.scheme.as_str(), target.value.as_str()), l))
        })
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::text[],$4::text[],$5::text[],$6::text[])
             WITH ORDINALITY w(site,key,type,title,n)
         ), del AS (
           DELETE FROM videos v WHERE $7 AND v.item_id=$1 AND v.provider=$2
             AND NOT EXISTS (SELECT FROM want w WHERE w.site=v.site AND w.key=v.key) RETURNING 1
         ), up AS (
           INSERT INTO videos(item_id,provider,site,key,type,title,position)
           SELECT $1,$2,site,key,type,title,n FROM want w
           -- A video that another provider holds stays as it is.
           WHERE NOT EXISTS (SELECT FROM videos v WHERE v.item_id=$1 AND v.site=w.site
             AND v.key=w.key
             AND (v.provider<>$2 OR (v.type,v.title) IS NOT DISTINCT FROM (w.type,w.title)))
           ON CONFLICT (item_id,site,key) DO UPDATE SET type=excluded.type,title=excluded.title
             WHERE videos.provider=$2
               AND (videos.type,videos.title) IS DISTINCT FROM (excluded.type,excluded.title)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(wanted.keys().map(|k| k.0).collect::<Vec<_>>())
    .bind(wanted.keys().map(|k| k.1).collect::<Vec<_>>())
    .bind(
        wanted
            .values()
            .map(|l| l.role.as_deref().unwrap_or("video"))
            .collect::<Vec<_>>(),
    )
    .bind(
        wanted
            .values()
            .map(|l| l.title.as_str())
            .collect::<Vec<_>>(),
    )
    .bind(item.full)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

fn minutes(value: Option<i32>) -> Option<i32> {
    value.filter(|n| *n > 0)
}

/// The columns of the table of the kind. What the best provider says replaces
/// a value; another only fills an empty one.
async fn details(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    let Some(detail) = &facts.detail else {
        return Ok(0);
    };
    // `new(column)` is the value to store: ($n, held) in the order of trust.
    let set = |columns: &[&str]| {
        let new = |i: usize, c: &str| {
            if item.leads {
                format!("coalesce(${},{c})", i + 2)
            } else {
                format!("coalesce({c},${})", i + 2)
            }
        };
        let values: Vec<String> = columns.iter().enumerate().map(|(i, c)| new(i, c)).collect();
        let columns = columns.join(",");
        let values = values.join(",");
        format!(
            "SET ({columns})=ROW({values}) WHERE item_id=$1 AND ({columns}) IS DISTINCT FROM ({values})"
        )
    };
    let changed = match detail {
        Detail::Movie(film) => {
            let status = optional(tx, "status", film.status.as_deref()).await?;
            let language = optional(tx, "language", film.original_language.as_deref()).await?;
            let sql = format!(
                "UPDATE movies {}",
                set(&[
                    "runtime_minutes",
                    "budget",
                    "revenue",
                    "status_id",
                    "language_id",
                    "country_ids",
                    "language_ids"
                ])
            );
            let money = |v: Option<u64>| v.filter(|v| *v > 0).and_then(|v| i64::try_from(v).ok());
            let mut changed = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(item.id)
                .bind(minutes(film.runtime))
                .bind(money(film.budget))
                .bind(money(film.revenue))
                .bind(status)
                .bind(language)
                .bind(codes(tx, "country", &film.countries).await?)
                .bind(codes(tx, "language", &film.languages).await?)
                .execute(&mut **tx)
                .await?
                .rows_affected();
            changed += sqlx::query(
                "UPDATE movies SET adult=coalesce($2,adult),animation=coalesce($3,animation)
                 WHERE item_id=$1 AND (adult,animation)
                   IS DISTINCT FROM (coalesce($2,adult),coalesce($3,animation))",
            )
            .bind(item.id)
            .bind(film.adult)
            .bind(film.animation)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            changed + releases(tx, item, &film.releases).await?
        }
        Detail::Tv(series) | Detail::Anime(series) => {
            let status = optional(tx, "status", series.status.as_deref()).await?;
            let format = optional(tx, "format", series.format.as_deref()).await?;
            let language = optional(tx, "language", series.original_language.as_deref()).await?;
            let broadcast = series.broadcast.as_ref();
            // Reads compute with the time zone, so only one the database knows.
            let timezone: Option<String> =
                sqlx::query_scalar("SELECT name FROM pg_timezone_names WHERE name=$1")
                    .bind(broadcast.and_then(|b| b.timezone.as_ref()))
                    .fetch_optional(&mut **tx)
                    .await?;
            let sql = format!(
                "UPDATE shows {}",
                set(&[
                    "season_count",
                    "episode_count",
                    "runtime_minutes",
                    "status_id",
                    "format_id",
                    "language_id",
                    "last_date",
                    "air_days",
                    "air_time",
                    "timezone",
                    "country_ids",
                    "language_ids",
                    "web_channel",
                    "channel_country",
                ])
            );
            let mut changed = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(item.id)
                .bind(series.seasons)
                .bind(series.episodes)
                .bind(minutes(series.runtimes.first().copied()))
                .bind(status)
                .bind(format)
                .bind(language)
                .bind(&series.last_air_date)
                .bind(broadcast.map(|b| &b.days).filter(|d| !d.is_empty()))
                .bind(broadcast.and_then(|b| b.time.as_ref()))
                .bind(timezone)
                .bind(codes(tx, "country", &series.countries).await?)
                .bind(codes(tx, "language", &series.languages).await?)
                .bind(broadcast.and_then(|b| b.web_channel.as_ref()))
                .bind(broadcast.and_then(|b| b.country.as_ref()))
                .execute(&mut **tx)
                .await?
                .rows_affected();
            changed += sqlx::query(
                // A wrong match can have marked it. Without an entry of its own at
                // AniDB or AniList, what is made in another language is no anime.
                "UPDATE shows s SET anime=n.anime,in_production=n.in_production
                 FROM (SELECT o.item_id,coalesce($3,o.in_production) AS in_production,
                     (o.anime OR $2) AND (l.code IS NULL OR l.code IN ('ja','zh','cn','ko')
                       OR EXISTS(SELECT FROM external_ids x WHERE x.provider IN ('anidb','anilist')
                         AND x.item_id IN (SELECT o.item_id
                           UNION ALL SELECT p.item_id FROM seasons p WHERE p.show_id=o.item_id)))
                       AS anime
                   FROM shows o LEFT JOIN terms l ON l.id=o.language_id WHERE o.item_id=$1) n
                 WHERE s.item_id=n.item_id
                   AND (s.anime,s.in_production) IS DISTINCT FROM (n.anime,n.in_production)",
            )
            .bind(item.id)
            .bind(matches!(detail, Detail::Anime(_)))
            .bind(series.in_production)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            let certifications: Vec<ReleaseEvent> = series
                .certifications
                .iter()
                .map(|(region, certification)| ReleaseEvent {
                    region: region.clone(),
                    certification: Some(certification.clone()),
                    ..Default::default()
                })
                .collect();
            changed + releases(tx, item, &certifications).await?
        }
        Detail::Person(person) => {
            let gender = match person.gender {
                Some(1) => Some("Female"),
                Some(2) => Some("Male"),
                Some(3) => Some("Non-binary"),
                _ => None,
            };
            let gender = optional(tx, "gender", gender).await?;
            let department = optional(tx, "department", person.department.as_deref()).await?;
            let sql = format!(
                "UPDATE people {}",
                set(&["gender_id", "department_id", "died", "birth_place"])
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(item.id)
                .bind(gender)
                .bind(department)
                .bind(&person.died)
                .bind(&person.birth_place)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        Detail::Season(season) | Detail::AnimeSeason(season) => {
            let sql = format!("UPDATE seasons {}", set(&["episode_count"]));
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(item.id)
                .bind(season.episode_count)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        Detail::Episode(episode) | Detail::AnimeEpisode(episode) => {
            let kind = optional(tx, "episode type", episode.category.as_deref()).await?;
            let sql = format!(
                "UPDATE episodes {}",
                set(&["runtime_minutes", "type_id", "production_code"])
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(item.id)
                .bind(minutes(episode.runtime))
                .bind(kind)
                .bind(&episode.production_code)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        Detail::Book(book) | Detail::Audiobook(book) => {
            let language = optional(tx, "language", book.language.as_deref()).await?;
            let format = serde_json::to_value(book.format)?;
            let changed = sqlx::query(
                "INSERT INTO books(item_id,language_id,format,edition)
                 SELECT $1,$2,$3,$4
                 WHERE NOT EXISTS (SELECT FROM books b WHERE b.item_id=$1
                   AND (b.language_id,b.format,b.edition) IS NOT DISTINCT FROM
                     (coalesce($2,b.language_id),$3,coalesce($4,b.edition)))
                 ON CONFLICT (item_id) DO UPDATE
                   SET language_id=coalesce(excluded.language_id,books.language_id),
                     format=excluded.format,edition=coalesce(excluded.edition,books.edition)
                 WHERE (books.language_id,books.format,books.edition) IS DISTINCT FROM
                   (coalesce(excluded.language_id,books.language_id),excluded.format,
                    coalesce(excluded.edition,books.edition))",
            )
            .bind(item.id)
            .bind(language)
            .bind(format.as_str().context("book format")?)
            .bind(&book.edition)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            changed + book_people(tx, item, book).await?
        }
        // Only shops say it, also of what MusicBrainz has.
        Detail::Recording(recording) if item.music => {
            mark_songs(tx, &[(item.id, recording.explicit)]).await?
        }
        // Store records add to what MusicBrainz has, or fill an item of their own.
        Detail::Recording(recording) if !item.music => {
            mark_songs(tx, &[(item.id, recording.explicit)]).await?
                + sqlx::query(
                    "UPDATE songs SET length_ms=coalesce(length_ms,$2),
               isrcs=coalesce(isrcs,nullif($3::text[],'{}'))
             WHERE item_id=$1 AND (length_ms IS NULL AND $2 IS NOT NULL
               OR isrcs IS NULL AND cardinality($3::text[])>0)",
                )
                .bind(item.id)
                .bind(recording.duration_ms.and_then(|v| i32::try_from(v).ok()))
                .bind(&recording.isrcs)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        Detail::Release(release) if !item.music => {
            let country = optional(tx, "country", release.country.as_deref()).await?;
            sqlx::query(
                "UPDATE releases SET country_id=coalesce(country_id,$2),barcode=coalesce(barcode,$3)
                 WHERE item_id=$1 AND (country_id IS NULL AND $2 IS NOT NULL
                   OR barcode IS NULL AND $3 IS NOT NULL)",
            )
            .bind(item.id)
            .bind(country)
            .bind(&release.barcode)
            .execute(&mut **tx)
            .await?
            .rows_affected()
        }
        _ => 0,
    };
    Ok(changed)
}

/// Release dates and certifications by country.
async fn releases(tx: &mut Tx<'_>, item: &Subject<'_>, events: &[ReleaseEvent]) -> Result<u64> {
    if events.is_empty() {
        return Ok(0);
    }
    let mut countries = Vec::new();
    let mut formats = Vec::new();
    let mut dates = Vec::new();
    let mut certifications = Vec::new();
    for event in events {
        let date = event.date.clone().filter(|d| !d.is_empty());
        let certification = event.certification.clone().filter(|c| !c.is_empty());
        if date.is_none() && certification.is_none() {
            continue;
        }
        countries.push(term(tx, "country", &event.region).await?);
        let format = event.format.map(|f| f.to_string());
        formats.push(optional(tx, "release format", format.as_deref()).await?);
        dates.push(date);
        certifications.push(certification);
    }
    if countries.is_empty() {
        return Ok(0);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT DISTINCT * FROM unnest($3::int2[],$4::int2[],$5::text[],$6::text[])
             w(country_id,format_id,date,certification)
         ), same AS (
           SELECT c.id,w.* FROM want w JOIN country_releases c ON c.item_id=$1 AND c.provider=$2
             AND (c.country_id,c.format_id,c.date,c.certification)
               IS NOT DISTINCT FROM (w.country_id,w.format_id,w.date,w.certification)
         ), del AS (
           DELETE FROM country_releases WHERE item_id=$1 AND provider=$2
             AND id NOT IN (SELECT id FROM same) RETURNING 1
         ), ins AS (
           INSERT INTO country_releases(item_id,provider,country_id,format_id,date,certification)
           SELECT $1,$2,w.* FROM want w WHERE NOT EXISTS (SELECT FROM same s
             WHERE (s.country_id,s.format_id,s.date,s.certification)
               IS NOT DISTINCT FROM (w.country_id,w.format_id,w.date,w.certification))
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(countries)
    .bind(formats)
    .bind(dates)
    .bind(certifications)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// A reviewed book names its authors, narrators and publisher without IDs.
async fn book_people(
    tx: &mut Tx<'_>,
    item: &Subject<'_>,
    book: &heya_metadata_api::BookDetails,
) -> Result<u64> {
    let named = |name: &str| Link {
        title: name.to_owned(),
        target: Some(Reference {
            kind: "person".into(),
            scheme: "name".into(),
            value: name.to_owned(),
        }),
        ..Default::default()
    };
    let mut links: Vec<Link> = Vec::new();
    for (relation, names) in [("author", &book.authors), ("narrator", &book.narrators)] {
        links.extend(names.iter().map(|name| Link {
            relation: relation.into(),
            ..named(name)
        }));
    }
    let mut changed = credits(tx, item, &links.iter().collect::<Vec<_>>()).await?;
    if let Some(publisher) = &book.publisher {
        let link = Link {
            relation: "publisher".into(),
            ..named(publisher)
        };
        changed += companies(tx, item, &[&link]).await?;
    }
    Ok(changed)
}

/// Find or add the items that links point to, and give those that nobody has
/// looked up the date, picture and length of the mention. Links without a
/// target are left out.
async fn mention<'a>(
    tx: &mut Tx<'_>,
    provider: &str,
    kind: &str,
    links: &[&'a Link],
) -> Result<Vec<(&'a Link, i32)>> {
    let named: Vec<&Link> = links
        .iter()
        .copied()
        .filter(|l| l.target.is_some() && !l.title.is_empty())
        .collect();
    let ids: Vec<[(&str, &str); 1]> = named
        .iter()
        .map(|l| {
            let target = l.target.as_ref().expect("filtered");
            // TMDB numbers its networks apart from its companies.
            let scheme = match (target.kind.as_str(), target.scheme.as_str()) {
                ("network", "tmdb") => "tmdb_network",
                (_, scheme) => scheme,
            };
            [(scheme, target.value.as_str())]
        })
        .collect();
    let wanted: Vec<(&str, &[(&str, &str)])> = named
        .iter()
        .zip(&ids)
        .map(|(l, ids)| (l.title.as_str(), ids.as_slice()))
        .collect();
    let found = items::find_or_create_many(tx, kind, &wanted).await?;
    let with: Vec<(i32, Option<String>, Option<&str>, Option<i32>)> = named
        .iter()
        .zip(&found)
        .map(|(l, id)| {
            let length = l
                .duration_ms
                .filter(|ms| *ms > 0 && items::kind(kind) == "song");
            (
                *id,
                day(l.date.as_deref()),
                l.image.as_deref(),
                length.and_then(|ms| i32::try_from(ms).ok()),
            )
        })
        .filter(|w| w.1.is_some() || w.2.is_some() || w.3.is_some())
        .collect();
    if !with.is_empty() {
        let picture = match items::kind(kind) {
            "person" => "profile",
            "episode" => "still",
            "album" | "release" | "song" => "cover",
            _ => "poster",
        };
        // Only an item with a record of its own can be known as it was.
        let filled: Vec<i32> = sqlx::query_scalar(concat!(
            "WITH want AS (
               SELECT DISTINCT ON (id) *
               FROM unnest($1::int[],$2::text[],$3::text[],$6::int[]) w(id,date,url,length)
               ORDER BY id
             ), added AS (
               INSERT INTO artwork(item_id,provider,type,url)
               SELECT w.id,$4,$5,w.url FROM want w JOIN items i ON i.id=w.id
               WHERE w.url IS NOT NULL AND (i.image_id IS NULL
                 -- The portrait of a provider that is trusted less makes way.
                 OR $5='profile' AND EXISTS (SELECT FROM artwork h WHERE h.id=i.image_id
                   AND array_position($7,h.provider)>array_position($7,$4)))
               ON CONFLICT (item_id,provider,type,url) DO NOTHING RETURNING id,item_id
             ), timed AS (
               UPDATE songs s SET length_ms=w.length FROM want w
               WHERE s.item_id=w.id AND s.length_ms IS NULL AND w.length IS NOT NULL
               RETURNING s.item_id AS id
             ), shown AS (
               UPDATE items i SET date=coalesce(i.date,w.date),image_id=coalesce(a.id,i.image_id)
               FROM want w LEFT JOIN added a ON a.item_id=w.id
               WHERE i.id=w.id AND (i.date IS NULL AND w.date IS NOT NULL
                 OR a.id IS NOT NULL)
               RETURNING i.id
             )
             SELECT f.id FROM (
               SELECT id FROM timed UNION SELECT id FROM shown
               -- A track list shows the lengths.
               UNION SELECT r.item_id FROM relations r JOIN timed t ON t.id=r.other_id
                 WHERE r.type='store_track'
               -- A title shows the portraits of its people.
               UNION SELECT c.item_id FROM credits c JOIN added a ON a.item_id=c.person_id
                 WHERE $5='profile'
             ) f
             WHERE EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=f.id)
                OR EXISTS (SELECT FROM sources s WHERE s.item_id=f.id AND ",
            crate::sources::has_answer!("s"),
            ")"
        ))
        .bind(with.iter().map(|w| w.0).collect::<Vec<_>>())
        .bind(with.iter().map(|w| w.1.as_deref()).collect::<Vec<_>>())
        .bind(with.iter().map(|w| w.2).collect::<Vec<_>>())
        .bind(provider)
        .bind(picture)
        .bind(with.iter().map(|w| w.3).collect::<Vec<_>>())
        .bind(TRUST)
        .fetch_all(&mut **tx)
        .await?;
        if !filled.is_empty() {
            items::changed_many(tx, &filled).await?;
        }
    }
    if items::kind(kind) == "song" {
        let marks: Vec<(i32, Option<Explicit>)> = named
            .iter()
            .zip(&found)
            .map(|(link, id)| (*id, link.explicit))
            .collect();
        mark_songs(tx, &marks).await?;
    }
    Ok(named.into_iter().zip(found).collect())
}

/// What a list says of its shows decides which of them are anime, until one has
/// an answer of its own. An entry of AniDB or AniList is one whatever it says.
pub(super) async fn mark_shows(tx: &mut Tx<'_>, found: &[(&Link, i32)]) -> Result<()> {
    let (ids, marks): (Vec<i32>, Vec<bool>) = found
        .iter()
        .filter_map(|(link, id)| {
            let kind = link.target.as_ref()?.kind.as_str();
            Some((*id, matches!(kind, "anime" | "anime_entry")))
        })
        .unzip();
    sqlx::query(
        "UPDATE shows s SET anime=w.anime
         FROM (SELECT id,bool_or(anime) AS anime
               FROM unnest($1::int[],$2::bool[]) x(id,anime) GROUP BY id) w
         WHERE s.item_id=w.id AND s.anime<>w.anime
           AND NOT EXISTS (SELECT FROM sources q WHERE q.item_id=w.id)
           AND (w.anime OR NOT EXISTS (SELECT FROM external_ids x
             WHERE x.item_id=w.id AND x.provider IN ('anidb','anilist')))",
    )
    .bind(ids)
    .bind(marks)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Keep what shops say of the songs' words. Of two that differ the greater one
/// stays, so that a song one shop calls explicit is held to be.
async fn mark_songs(tx: &mut Tx<'_>, songs: &[(i32, Option<Explicit>)]) -> Result<u64> {
    let (ids, marks): (Vec<i32>, Vec<&str>) = songs
        .iter()
        .filter_map(|(id, mark)| Some((*id, mark.as_ref()?.name())))
        .unzip();
    if ids.is_empty() {
        return Ok(0);
    }
    let changed: Vec<i32> = sqlx::query_scalar(
        "UPDATE songs s SET explicit=greatest(s.explicit,w.mark)
         FROM (SELECT id,max(mark::explicit_mark) AS mark
               FROM unnest($1::int[],$2::text[]) x(id,mark) GROUP BY id) w
         WHERE s.item_id=w.id AND s.explicit IS DISTINCT FROM greatest(s.explicit,w.mark)
         RETURNING s.item_id",
    )
    .bind(ids)
    .bind(marks)
    .fetch_all(&mut **tx)
    .await?;
    if !changed.is_empty() {
        items::changed_many(tx, &changed).await?;
    }
    Ok(changed.len() as u64)
}

/// People who worked on the item.
async fn credits(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[&Link]) -> Result<u64> {
    if links.is_empty() {
        return Ok(0);
    }
    if item.provider == "tvmaze" {
        super::people::claim(tx, item.id, links).await?;
    }
    let people = mention(tx, item.provider, "person", links).await?;
    if people.is_empty() {
        return Ok(0);
    }
    // Jobs that are a relation of their own. All others are the crew.
    let mut own = Vec::new();
    for job in ["actor", "creator", "author", "narrator"] {
        own.push(term(tx, "job", job).await?);
    }
    let mut jobs = Vec::with_capacity(people.len());
    for (link, _) in &people {
        let job = match link.relation.as_str() {
            "cast" | "guest_stars" => "actor",
            "creator" => "creator",
            "author" => "author",
            "narrator" => "narrator",
            _ => link.role.as_deref().unwrap_or("crew"),
        };
        jobs.push(term(tx, "job", job).await?);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT DISTINCT ON (person_id,job_id,character) *
           FROM unnest($3::int[],$4::int2[],$5::text[],$6::int[],$7::bool[])
             w(person_id,job_id,character,position,guest)
           ORDER BY person_id,job_id,character,position
         ), del AS (
           DELETE FROM credits c WHERE $8 AND c.item_id=$1 AND c.provider=$2
             -- Guests, each job of its own and the crew are replaced apart.
             AND CASE WHEN c.guest THEN -1 WHEN c.job_id=ANY($9) THEN c.job_id ELSE 0 END IN (
               SELECT CASE WHEN guest THEN -1 WHEN job_id=ANY($9) THEN job_id ELSE 0 END FROM want)
             AND NOT EXISTS (SELECT FROM want w WHERE w.person_id=c.person_id AND w.job_id=c.job_id
               AND w.character IS NOT DISTINCT FROM c.character)
           RETURNING 1
         ), up AS (
           INSERT INTO credits(item_id,provider,person_id,job_id,character,position,guest)
           SELECT $1,$2,w.* FROM want w
           WHERE NOT EXISTS (SELECT FROM credits c WHERE c.item_id=$1 AND c.provider=$2
             AND c.person_id=w.person_id AND c.job_id=w.job_id
             AND c.character IS NOT DISTINCT FROM w.character
             AND (c.position,c.guest) IS NOT DISTINCT FROM (w.position,w.guest))
           ON CONFLICT (item_id,person_id,job_id,provider,character) DO UPDATE
             SET position=excluded.position,guest=excluded.guest
             WHERE (credits.position,credits.guest) IS DISTINCT FROM (excluded.position,excluded.guest)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(people.iter().map(|p| p.1).collect::<Vec<_>>())
    .bind(jobs)
    .bind(people.iter().map(|p| p.0.character.as_deref()).collect::<Vec<_>>())
    .bind(people.iter().map(|p| p.0.position).collect::<Vec<_>>())
    .bind(
        people
            .iter()
            .map(|p| p.0.relation == "guest_stars")
            .collect::<Vec<_>>(),
    )
    .bind(item.full)
    .bind(own)
    .fetch_one(&mut **tx)
    .await?;
    if changed > 0 && matches!(item.provider, "tmdb" | "tvmaze") {
        super::people::due(tx, &[item.id]).await?;
    }
    Ok(changed as u64)
}

/// The titles a person worked on. The title's own answer is the authority, so
/// this only adds.
async fn filmography(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[&Link]) -> Result<u64> {
    let mut changed = 0;
    for kind in ["movie", "tv"] {
        let of: Vec<&Link> = links
            .iter()
            .copied()
            .filter(|l| l.target.as_ref().is_some_and(|t| t.kind == kind))
            .collect();
        if of.is_empty() {
            continue;
        }
        let found = mention(tx, item.provider, kind, &of).await?;
        let mut jobs = Vec::with_capacity(found.len());
        for (link, _) in &found {
            let job = if link.character.is_some() {
                "actor"
            } else {
                link.role.as_deref().unwrap_or("crew")
            };
            jobs.push(term(tx, "job", job).await?);
        }
        let added = sqlx::query(
            "INSERT INTO credits(item_id,person_id,provider,job_id,character)
             SELECT w.title,$1,$2,w.job,w.character
             FROM unnest($3::int[],$4::int2[],$5::text[]) w(title,job,character)
             ON CONFLICT DO NOTHING",
        )
        .bind(item.id)
        .bind(item.provider)
        .bind(found.iter().map(|f| f.1).collect::<Vec<_>>())
        .bind(jobs)
        .bind(
            found
                .iter()
                .map(|f| f.0.character.as_deref())
                .collect::<Vec<_>>(),
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if added > 0 && matches!(item.provider, "tmdb" | "tvmaze") {
            let titles: Vec<i32> = found.iter().map(|f| f.1).collect();
            super::people::due(tx, &titles).await?;
        }
        changed += added;
    }
    Ok(changed)
}

/// Studios, networks and publishers.
async fn companies(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[&Link]) -> Result<u64> {
    if links.is_empty() {
        return Ok(0);
    }
    // A schedule can name a network without an ID.
    let named: Vec<Link> = links
        .iter()
        .map(|l| {
            let mut link = (*l).clone();
            if link.target.is_none() {
                link.target = Some(Reference {
                    kind: "company".into(),
                    scheme: "name".into(),
                    value: link.title.clone(),
                });
            }
            link
        })
        .collect();
    let found = mention(
        tx,
        item.provider,
        "company",
        &named.iter().collect::<Vec<_>>(),
    )
    .await?;
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT DISTINCT ON (company_id,role) * FROM unnest($3::int[],$4::text[])
             WITH ORDINALITY w(company_id,role,position) ORDER BY company_id,role,position
         ), del AS (
           DELETE FROM item_companies c WHERE $5 AND c.item_id=$1 AND c.provider=$2
             AND c.role IN (SELECT role FROM want)
             AND NOT EXISTS (SELECT FROM want w WHERE w.company_id=c.company_id AND w.role=c.role)
           RETURNING 1
         ), ins AS (
           INSERT INTO item_companies(item_id,provider,company_id,role,position)
           SELECT $1,$2,company_id,role,least(position,32000) FROM want
           ON CONFLICT DO NOTHING RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM ins)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(found.iter().map(|f| f.1).collect::<Vec<_>>())
    .bind(
        found
            .iter()
            .map(|f| match f.0.relation.as_str() {
                "network" => "network",
                "publisher" => "publisher",
                _ => "studio",
            })
            .collect::<Vec<_>>(),
    )
    .bind(item.full)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Relations of one type from the item, or to it when `reverse`.
async fn relate(
    tx: &mut Tx<'_>,
    item: &Subject<'_>,
    kind: &str,
    links: &[(&Link, i32)],
    reverse: bool,
    complete: bool,
) -> Result<u64> {
    if links.is_empty() {
        return Ok(0);
    }
    let others: Vec<i32> = links.iter().map(|l| l.1).collect();
    let (from, to): (Vec<i32>, Vec<i32>) = others
        .iter()
        .map(|&other| {
            if reverse {
                (other, item.id)
            } else {
                (item.id, other)
            }
        })
        .unzip();
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT DISTINCT ON (item_id,other_id) item_id,other_id,position,score,
             mark::explicit_mark AS explicit
           FROM unnest($3::int[],$4::int[],$5::int[],$6::real[],$9::text[])
             w(item_id,other_id,position,score,mark)
           WHERE item_id<>other_id ORDER BY item_id,other_id,position,score DESC NULLS LAST
         ), del AS (
           DELETE FROM relations r WHERE $7 AND r.item_id=$8 AND r.type=$2 AND r.provider=$1
             AND r.other_id NOT IN (SELECT other_id FROM want) RETURNING 1
         ), up AS (
           INSERT INTO relations(item_id,other_id,provider,type,position,score,explicit)
           SELECT item_id,other_id,$1,$2,position,score,explicit FROM want w
           WHERE NOT EXISTS (SELECT FROM relations r WHERE r.item_id=w.item_id AND r.type=$2
             AND r.other_id=w.other_id AND r.provider=$1
             AND (r.position,r.score,r.explicit)
               IS NOT DISTINCT FROM (coalesce(w.position,r.position),w.score,
                 coalesce(w.explicit,r.explicit)))
           ON CONFLICT (item_id,type,other_id,provider) DO UPDATE
             SET position=coalesce(excluded.position,relations.position),score=excluded.score,
               explicit=coalesce(excluded.explicit,relations.explicit)
             WHERE (relations.position,relations.score,relations.explicit) IS DISTINCT FROM
               (coalesce(excluded.position,relations.position),excluded.score,
                coalesce(excluded.explicit,relations.explicit))
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.provider)
    .bind(kind)
    .bind(from)
    .bind(to)
    .bind(links.iter().map(|l| l.0.position).collect::<Vec<_>>())
    .bind(
        links
            .iter()
            .map(|l| l.0.score.map(|s| s as f32))
            .collect::<Vec<_>>(),
    )
    .bind(complete && !reverse)
    .bind(item.id)
    .bind(
        links
            .iter()
            .map(|l| l.0.explicit.map(Explicit::name))
            .collect::<Vec<_>>(),
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// Albums, releases and songs that only a store has mentioned get an artist
/// line, so that they appear with their artist.
async fn credit_lines(
    tx: &mut Tx<'_>,
    table: &str,
    made: &[(i32, Vec<(i32, String)>)],
) -> Result<()> {
    if made.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "SELECT item_id FROM {table} WHERE item_id=ANY($1) AND artist_credit_id IS NULL FOR UPDATE"
    );
    let empty: BTreeSet<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(made.iter().map(|m| m.0).collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .collect();
    let lines: BTreeMap<i32, &Vec<(i32, String)>> = made
        .iter()
        .filter(|m| empty.contains(&m.0) && !m.1.is_empty())
        .map(|m| (m.0, &m.1))
        .collect();
    if lines.is_empty() {
        return Ok(());
    }
    let ids: Vec<i32> = sqlx::query_scalar(
        "INSERT INTO artist_credits(id)
         SELECT nextval(pg_get_serial_sequence('artist_credits','id'))
         FROM generate_series(1,$1) RETURNING id",
    )
    .bind(lines.len() as i32)
    .fetch_all(&mut **tx)
    .await?;
    let (mut credit, mut artist, mut position, mut name) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (&id, (_, names)) in ids.iter().zip(&lines) {
        for (i, (who, printed)) in names.iter().enumerate() {
            credit.push(id);
            artist.push(*who);
            position.push(i as i16);
            name.push(printed.as_str());
        }
    }
    sqlx::query(
        "INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name,join_phrase)
         SELECT c,a,p,n,CASE WHEN lead(p) OVER (PARTITION BY c ORDER BY p) IS NOT NULL THEN ', ' END
         FROM unnest($1::int[],$2::int[],$3::int2[],$4::text[]) w(c,a,p,n)",
    )
    .bind(credit)
    .bind(artist)
    .bind(position)
    .bind(name)
    .execute(&mut **tx)
    .await?;
    let sql = format!(
        "UPDATE {table} t SET artist_credit_id=w.c FROM unnest($1::int[],$2::int[]) w(id,c)
         WHERE t.item_id=w.id"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(lines.keys().copied().collect::<Vec<_>>())
        .bind(ids)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The albums and releases that a store lists for an artist, and the artists
/// that it names on a record.
async fn discography(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[Link]) -> Result<u64> {
    let mut changed = 0;
    let artists: Vec<&Link> = links
        .iter()
        .filter(|l| l.relation == "artist_credit")
        .collect();
    if !artists.is_empty() && !item.music {
        let found = mention(tx, item.provider, "artist", &artists).await?;
        let line: Vec<(i32, String)> = found.iter().map(|f| (f.1, f.0.title.clone())).collect();
        let table = match item.kind.as_str() {
            "album" => Some("albums"),
            "release" => Some("releases"),
            "song" => Some("songs"),
            _ => None,
        };
        if let Some(table) = table {
            credit_lines(tx, table, &[(item.id, line)]).await?;
        }
    }
    for (relation, kind, table) in [
        ("release_group", "album", "albums"),
        ("release", "release", "releases"),
        ("top_track", "song", "songs"),
    ] {
        let of: Vec<&Link> = links.iter().filter(|l| l.relation == relation).collect();
        if of.is_empty() {
            continue;
        }
        let found = mention(tx, item.provider, kind, &of).await?;
        if item.kind == "artist" {
            let name: String = sqlx::query_scalar("SELECT title FROM items WHERE id=$1")
                .bind(item.id)
                .fetch_one(&mut **tx)
                .await?;
            let made: Vec<(i32, Vec<(i32, String)>)> = found
                .iter()
                .map(|f| (f.1, vec![(item.id, name.clone())]))
                .collect();
            credit_lines(tx, table, &made).await?;
            if relation == "release" {
                changed += release_types(tx, &found).await?;
            }
            let latest = of.iter().filter_map(|l| day(l.date.as_deref())).max();
            changed += sqlx::query(
                "UPDATE artists SET latest_release=$2 WHERE item_id=$1
                   AND $2 IS NOT NULL AND latest_release IS DISTINCT FROM greatest(latest_release,$2)",
            )
            .bind(item.id)
            .bind(latest)
            .execute(&mut **tx)
            .await?
            .rows_affected();
        }
        // The chart itself, in its order: its songs are only credited above.
        if item.kind == "artist" && relation == "top_track" {
            changed += relate(tx, item, "top_track", &found, false, true).await?;
        } else if item.kind == "song" && kind == "release" {
            changed += relate(tx, item, "release", &found, false, false).await?;
        }
    }
    let tracks: Vec<&Link> = links.iter().filter(|l| l.relation == "track").collect();
    if item.kind == "release" && !item.music && !tracks.is_empty() {
        changed += track_list(tx, item, &tracks).await?;
    }
    Ok(changed)
}

/// Album, single or EP, as a store says it of a release it lists. The names are
/// those of the album types; stores have no name for a compilation.
pub(crate) fn store_type(title: &str, said: Option<&str>) -> Option<&'static str> {
    let title = title.to_lowercase();
    if title.ends_with(" - single") {
        return Some("Single");
    }
    if title.ends_with(" - ep") {
        return Some("EP");
    }
    match said?.to_lowercase().as_str() {
        "single" => Some("Single"),
        "ep" => Some("EP"),
        "album" | "compile" | "compilation" => Some("Album"),
        _ => None,
    }
}

/// Keep the types on the releases that have no release group to say it.
async fn release_types(tx: &mut Tx<'_>, found: &[(&Link, i32)]) -> Result<u64> {
    let (ids, names): (Vec<i32>, Vec<&str>) = found
        .iter()
        .filter_map(|f| Some((f.1, store_type(&f.0.title, f.0.role.as_deref())?)))
        .unzip();
    set_release_types(tx, ids, names).await
}

async fn set_release_types(tx: &mut Tx<'_>, ids: Vec<i32>, names: Vec<&str>) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE releases r SET type_id=t.id FROM unnest($1::int[],$2::text[]) u(id,name), terms t
         WHERE r.item_id=u.id AND r.album_id IS NULL AND t.family='album type' AND t.name=u.name
           AND r.type_id IS DISTINCT FROM t.id",
    )
    .bind(ids)
    .bind(names)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// The tracks of a release that MusicBrainz does not have.
async fn track_list(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[&Link]) -> Result<u64> {
    let found = mention(tx, item.provider, "song", links).await?;
    let mut rows: Vec<(i16, i16, i32, Option<i32>, Option<&str>)> = found
        .iter()
        .enumerate()
        .map(|(i, (link, song))| {
            (
                link.medium.unwrap_or(1).clamp(1, 999) as i16,
                link.position.unwrap_or(i as i32 + 1).clamp(0, 32000) as i16,
                *song,
                link.duration_ms.and_then(|v| i32::try_from(v).ok()),
                link.track_number.as_deref(),
            )
        })
        .collect();
    if rows.is_empty() {
        return Ok(0);
    }
    rows.sort_by_key(|r| (r.0, r.1));
    rows.dedup_by_key(|r| (r.0, r.1));
    let same: bool = sqlx::query_scalar(
        "SELECT coalesce(array_agg((d.position,t.position,t.song_id)::text ORDER BY d.position,t.position),'{}')
           = (SELECT coalesce(array_agg((w.d,w.p,w.s)::text ORDER BY w.d,w.p),'{}')
              FROM unnest($2::int2[],$3::int2[],$4::int[]) w(d,p,s))
         FROM discs d JOIN tracks t ON t.disc_id=d.id WHERE d.release_id=$1",
    )
    .bind(item.id)
    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .fetch_one(&mut **tx)
    .await?;
    if same {
        return Ok(0);
    }
    sqlx::query("DELETE FROM discs WHERE release_id=$1")
        .bind(item.id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "WITH want AS (
           SELECT * FROM unnest($2::int2[],$3::int2[],$4::int[],$5::int[],$6::text[])
             w(disc,position,song_id,length_ms,number)
         ), made AS (
           INSERT INTO discs(release_id,position,track_count)
           SELECT $1,disc,count(*) FROM want GROUP BY disc RETURNING id,position
         )
         INSERT INTO tracks(release_id,disc_id,song_id,position,length_ms,number)
         SELECT $1,m.id,w.song_id,w.position,w.length_ms,w.number
         FROM want w JOIN made m ON m.position=w.disc",
    )
    .bind(item.id)
    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.3).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.4).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(rows.len() as u64)
}

/// The seasons of a show by number, adding those that are missing. A season is
/// the same whoever names it: there is one for each number.
async fn seasons(
    tx: &mut Tx<'_>,
    provider: &str,
    show: i32,
    wanted: &[(i32, Option<&Link>)],
) -> Result<HashMap<i32, i32>> {
    let read = "SELECT number,item_id FROM seasons WHERE show_id=$1 AND number=ANY($2)";
    let numbers: Vec<i32> = wanted.iter().map(|w| w.0).collect();
    let mut found: HashMap<i32, i32> = sqlx::query_as::<_, (i32, i32)>(read)
        .bind(show)
        .bind(&numbers)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .collect();
    // The ID that each link gives, else one that only this service uses.
    let names: Vec<(i32, String, String, String)> = wanted
        .iter()
        .map(|&(number, link)| {
            let (scheme, value) = link
                .and_then(|l| l.target.as_ref())
                .map(|t| (t.scheme.clone(), t.value.clone()))
                .unwrap_or_else(|| ("show".into(), format!("{show}/{number}")));
            let name = link
                .map(|l| l.title.clone())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| format!("Season {number}"));
            (number, name, scheme, value)
        })
        .collect();
    let ids: Vec<[(&str, &str); 1]> = names
        .iter()
        .map(|n| [(n.2.as_str(), n.3.as_str())])
        .collect();
    let new: Vec<usize> = (0..names.len())
        .filter(|&i| !found.contains_key(&names[i].0))
        .collect();
    let create: Vec<(&str, &[(&str, &str)])> = new
        .iter()
        .map(|&i| (names[i].1.as_str(), ids[i].as_slice()))
        .collect();
    let made = items::find_or_create_many(tx, "season", &create).await?;
    if !made.is_empty() {
        sqlx::query(
            "INSERT INTO seasons(item_id,show_id,number)
             SELECT i,$1,n FROM unnest($2::int[],$3::int[]) w(i,n) ON CONFLICT DO NOTHING",
        )
        .bind(show)
        .bind(&made)
        .bind(new.iter().map(|&i| names[i].0).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await?;
        items::changed_many(tx, &made).await?;
        found = sqlx::query_as::<_, (i32, i32)>(read)
            .bind(show)
            .bind(&numbers)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect();
    }
    // A second provider's ID for a season that was there.
    let (mut owner, mut providers, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for (number, _, scheme, value) in &names {
        if scheme != "show"
            && let Some(&season) = found.get(number)
        {
            owner.push(season);
            providers.push(scheme.as_str());
            values.push(value.as_str());
        }
    }
    sqlx::query(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT i,'season',p,v FROM unnest($1::int[],$2::text[],$3::text[]) w(i,p,v)
         ON CONFLICT DO NOTHING",
    )
    .bind(owner)
    .bind(providers)
    .bind(values)
    .execute(&mut **tx)
    .await?;
    named(
        tx,
        provider,
        wanted
            .iter()
            .filter_map(|w| Some((*found.get(&w.0)?, w.1?))),
    )
    .await?;
    Ok(found)
}

/// The episodes of a season by number. An episode of another provider is taken
/// to be the same when their dates do not disagree.
pub(super) async fn episodes(
    tx: &mut Tx<'_>,
    provider: &str,
    season: i32,
    wanted: &[&Link],
) -> Result<u64> {
    let mut by_number = BTreeMap::<i32, &Link>::new();
    for link in wanted {
        if let Some(number) = link.position {
            by_number.entry(number).or_insert(link);
        }
    }
    if by_number.is_empty() {
        return Ok(0);
    }
    let held: HashMap<i32, (i32, Option<String>)> =
        sqlx::query_as::<_, (i32, i32, Option<String>)>(
            "SELECT e.number,e.item_id,i.date FROM episodes e JOIN items i ON i.id=e.item_id
         WHERE e.season_id=$1",
        )
        .bind(season)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|(number, id, date)| (number, (id, date)))
        .collect();
    let owned: Vec<(i32, &Link)> = by_number
        .iter()
        .map(|(&number, &link)| (number, link))
        .collect();
    let numbered: Vec<String> = owned
        .iter()
        .map(|(number, _)| format!("{season}/{number}"))
        .collect();
    let new: Vec<usize> = (0..owned.len())
        .filter(|&i| !held.contains_key(&owned[i].0))
        .collect();
    let keys: Vec<[(&str, &str); 1]> = new
        .iter()
        .map(|&i| {
            match &owned[i].1.target {
                Some(t) => [(t.scheme.as_str(), t.value.as_str())],
                // Only this service uses it.
                None => [("season", numbered[i].as_str())],
            }
        })
        .collect();
    let titles: Vec<String> = new
        .iter()
        .map(|&i| {
            let title = &owned[i].1.title;
            if title.is_empty() {
                format!("Episode {}", owned[i].0)
            } else {
                title.clone()
            }
        })
        .collect();
    let create: Vec<(&str, &[(&str, &str)])> = titles
        .iter()
        .zip(&keys)
        .map(|(title, keys)| (title.as_str(), keys.as_slice()))
        .collect();
    let made = items::find_or_create_many(tx, "episode", &create).await?;
    let mut changed = 0;
    if !made.is_empty() {
        changed += sqlx::query(
            "INSERT INTO episodes(item_id,season_id,number)
             SELECT i,$1,n FROM unnest($2::int[],$3::int[]) w(i,n) ON CONFLICT DO NOTHING",
        )
        .bind(season)
        .bind(&made)
        .bind(new.iter().map(|&i| owned[i].0).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    let mut all: Vec<(i32, &Link)> = new
        .iter()
        .zip(&made)
        .map(|(&i, &id)| (id, owned[i].1))
        .collect();
    for &(number, link) in &owned {
        if let Some((id, date)) = held.get(&number) {
            let same = date.is_none()
                || day(link.date.as_deref()).is_none_or(|d| date.as_ref() == Some(&d));
            if provider == "tmdb" || same {
                all.push((*id, link));
            }
        }
    }
    let (mut owner, mut providers, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for (id, link) in &all {
        if let Some(target) = &link.target {
            owner.push(*id);
            providers.push(target.scheme.as_str());
            values.push(target.value.as_str());
        }
    }
    changed += sqlx::query(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT i,'episode',p,v FROM unnest($1::int[],$2::text[],$3::text[]) w(i,p,v)
         ON CONFLICT DO NOTHING",
    )
    .bind(owner)
    .bind(providers)
    .bind(values)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    changed += sqlx::query(
        "UPDATE episodes e SET runtime_minutes=coalesce(e.runtime_minutes,w.r)
         FROM unnest($1::int[],$2::int[]) w(i,r)
         WHERE e.item_id=w.i AND e.runtime_minutes IS NULL AND w.r IS NOT NULL",
    )
    .bind(all.iter().map(|a| a.0).collect::<Vec<_>>())
    .bind(
        all.iter()
            .map(|a| a.1.duration_ms.map(|d| (d / 60_000) as i32))
            .collect::<Vec<_>>(),
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();
    changed += named(tx, provider, all.into_iter()).await?;
    Ok(changed)
}

/// What a listing says about its seasons or episodes. The name of an item that
/// has an answer of its own is left as it is.
pub(super) async fn named<'a>(
    tx: &mut Tx<'_>,
    provider: &str,
    mentioned: impl Iterator<Item = (i32, &'a Link)>,
) -> Result<u64> {
    let mentioned: Vec<(i32, &Link)> = mentioned.collect();
    if mentioned.is_empty() {
        return Ok(0);
    }
    let ids: Vec<i32> = mentioned.iter().map(|m| m.0).collect();
    let changed: Vec<i32> = sqlx::query_scalar(concat!(
        "WITH want AS (
           SELECT DISTINCT ON (id) * FROM unnest($1::int[],$2::text[],$3::text[],$4::text[],$5::text[])
             w(id,title,date,overview,url) ORDER BY id
         ), renamed AS (
           UPDATE items i SET title=w.title,date=w.date
           FROM (SELECT w.id,
                   CASE WHEN k.other AND i.title !~ '^Episode [0-9]+$' THEN i.title
                     ELSE coalesce(nullif(w.title,''),i.title) END AS title,
                   CASE WHEN k.other THEN coalesce(i.date,w.date)
                     ELSE coalesce(w.date,i.date) END AS date
                 FROM want w JOIN items i ON i.id=w.id CROSS JOIN LATERAL (
                   -- What another provider says of an episode comes before AniDB.
                   SELECT $6='anidb' AND EXISTS (SELECT FROM external_ids x WHERE x.item_id=i.id
                     AND x.provider NOT IN ('anidb','season')) AS other) k) w
           WHERE i.id=w.id
             AND NOT EXISTS (SELECT FROM sources s WHERE s.item_id=i.id AND ", crate::sources::has_answer!("s"), ")
             AND (i.title,i.date) IS DISTINCT FROM (w.title,w.date)
           RETURNING i.id
         ), described AS (
           INSERT INTO descriptions(item_id,provider,type,text)
           SELECT id,$6,'overview',overview FROM want w WHERE overview<>''
             AND NOT EXISTS (SELECT FROM descriptions d WHERE d.item_id=w.id AND d.provider=$6
               AND d.type='overview' AND d.language_id IS NULL AND d.text=w.overview)
           ON CONFLICT (item_id,provider,type,language_id) DO UPDATE SET text=excluded.text
             WHERE descriptions.text<>excluded.text
           RETURNING item_id
         ), pictured AS (
           INSERT INTO artwork(item_id,provider,type,url)
           SELECT w.id,$6,CASE i.kind WHEN 'episode' THEN 'still' ELSE 'poster' END,w.url
           FROM want w JOIN items i ON i.id=w.id WHERE w.url<>''
           ON CONFLICT (item_id,provider,type,url) DO NOTHING RETURNING item_id
         )
         SELECT id FROM renamed UNION SELECT item_id FROM described
         UNION SELECT item_id FROM pictured"
    ))
    .bind(&ids)
    .bind(mentioned.iter().map(|m| m.1.title.as_str()).collect::<Vec<_>>())
    .bind(
        mentioned
            .iter()
            .map(|m| day(m.1.date.as_deref()))
            .collect::<Vec<_>>(),
    )
    .bind(
        mentioned
            .iter()
            .map(|m| m.1.overview.as_deref())
            .collect::<Vec<_>>(),
    )
    .bind(
        mentioned
            .iter()
            .map(|m| m.1.image.as_deref())
            .collect::<Vec<_>>(),
    )
    .bind(provider)
    .fetch_all(&mut **tx)
    .await?;
    if !changed.is_empty() {
        choose(tx, &changed).await?;
        items::changed_many(tx, &changed).await?;
    }
    Ok(changed.len() as u64)
}

/// Store the numbers that a provider's own order gives to episodes, whatever
/// place they have here.
pub(super) async fn numbered(tx: &mut Tx<'_>, provider: &str, links: &[Link]) -> Result<u64> {
    let (mut schemes, mut values, mut orders, mut season, mut number) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for link in links.iter().filter(|l| l.relation == "placement") {
        let Some(target) = &link.target else {
            continue;
        };
        for place in &link.placements {
            let mut add = |order: String, s: i32, n: &str| {
                schemes.push(target.scheme.as_str());
                values.push(target.value.as_str());
                orders.push(order);
                season.push(s);
                number.push(n.to_owned());
            };
            add(place.scheme.clone(), place.season, &place.episode);
            if let Some(absolute) = &place.absolute {
                add(format!("{} absolute", place.scheme), 0, absolute);
            }
        }
    }
    if values.is_empty() {
        return Ok(0);
    }
    let numbered: Vec<i32> = sqlx::query_scalar(
        "INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
         SELECT e.item_id,$1,w.o,w.s,w.n
         FROM unnest($2::text[],$3::text[],$4::text[],$5::int[],$6::text[]) w(p,v,o,s,n)
         JOIN external_ids x ON x.kind='episode' AND x.provider=w.p AND x.value=w.v
         JOIN episodes e ON e.item_id=x.item_id
         ON CONFLICT DO NOTHING RETURNING episode_id",
    )
    .bind(provider)
    .bind(schemes)
    .bind(values)
    .bind(orders)
    .bind(season)
    .bind(number)
    .fetch_all(&mut **tx)
    .await?;
    if !numbered.is_empty() {
        items::changed_many(tx, &numbered).await?;
    }
    Ok(numbered.len() as u64)
}

/// Place the entries of an anime again from the answers that are kept of it.
/// What those say of each AniDB ID comes back.
pub(super) async fn renumber(tx: &mut Tx<'_>, show: i32) -> Result<HashMap<String, String>> {
    let mut said = HashMap::new();
    let Some((_, lists)) = super::anime_sources::saved(tx, show).await? else {
        return Ok(said);
    };
    for link in lists.links.iter().filter(|l| l.relation == "cour") {
        if let (Some(id), Some(place)) = (link.external_ids.get("anidb"), link.placements.first()) {
            let place = match place.scheme.as_str() {
                "absolute" => format!("episode {} of the whole series", place.episode),
                scheme => format!("{scheme} S{}E{}", place.season, place.episode),
            };
            said.insert(
                id.clone(),
                format!("Anime Lists: the entry starts at {place}"),
            );
        }
    }
    let item = Subject {
        id: show,
        kind: "show".into(),
        provider: "anime_lists",
        language: "und",
        music: false,
        leads: false,
        full: false,
        saved: Chosen::default(),
    };
    numbering(tx, &item, &lists.links).await?;
    super::anime::seasons::place(tx, show, &lists, item.provider).await?;
    let entries: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT s.key,a.body FROM sources s JOIN answers a ON a.source_id=s.id
         WHERE s.item_id=$1 AND s.provider='anidb' AND s.section='anime' ORDER BY s.id",
    )
    .bind(show)
    .fetch_all(&mut **tx)
    .await?;
    for (key, body) in entries {
        let key = crate::movies::SourceKey::new("anidb", "anime", &key, "und");
        let Some(facts) = super::anime_sources::parse(&key, &crate::sources::unpack(&body)?) else {
            continue;
        };
        let episodes = facts.links.iter().filter(|l| l.relation == "episode");
        let episodes: Vec<&Link> = episodes.collect();
        for link in &episodes {
            if let (Some(target), Some(place)) = (&link.target, link.placements.first()) {
                let entry = link.external_ids.get("anidb_parent");
                let text = format!(
                    "AniDB entry {} has E{} {} “{}”",
                    entry.map_or("", String::as_str),
                    place.episode,
                    link.date.as_deref().unwrap_or("no day"),
                    link.title
                );
                said.insert(format!("episode {}", target.value), text);
            }
        }
        super::anime::spread::episodes(tx, show, "anidb", &episodes).await?;
    }
    Ok(said)
}

/// Where episodes stand in other numberings, and the AniDB, AniList and MAL
/// entries of the parts of an anime.
async fn numbering(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[Link]) -> Result<u64> {
    let mut changed = numbered(tx, item.provider, links).await?;
    // An entry that is one whole season gives its IDs to that season. One with
    // a season at TMDB alone runs through several of TVDB's, as ours then must.
    let wide: Vec<i32> = sqlx::query_scalar(
        "SELECT s.number FROM seasons s JOIN episodes e ON e.season_id=s.item_id
         JOIN episode_numbers n ON n.episode_id=e.item_id AND n.provider='tvdb'
           AND n.ordering='tvdb' AND n.season>0
         WHERE s.show_id=$1 AND s.number>0
         GROUP BY s.number HAVING count(DISTINCT n.season)>1",
    )
    .bind(item.id)
    .fetch_all(&mut **tx)
    .await?;
    let whole = |link: &&Link| match link.placements.first() {
        Some(place) => place.scheme != "tmdb" || wide.contains(&place.season),
        None => false,
    };
    let mut parts = BTreeMap::<i32, Vec<&Link>>::new();
    for link in links.iter().filter(|l| l.relation == "cour").filter(whole) {
        if let Some(place) = link.placements.first().filter(|p| p.season > 0) {
            parts.entry(place.season).or_default().push(link);
        }
    }
    if item.kind == "show" && !parts.is_empty() {
        let wanted: Vec<(i32, Option<&Link>)> = parts.keys().map(|&n| (n, None)).collect();
        let found = seasons(tx, item.provider, item.id, &wanted).await?;
        let (mut owner, mut providers, mut values) = (Vec::new(), Vec::new(), Vec::new());
        for (number, entries) in &parts {
            let (Some(&season), [entry]) = (found.get(number), entries.as_slice()) else {
                continue;
            };
            let target = entry.target.iter().map(|t| (&t.scheme, &t.value));
            for (provider, value) in entry.external_ids.iter().chain(target) {
                owner.push(season);
                providers.push(provider.as_str());
                values.push(value.as_str());
            }
        }
        let named: Vec<i32> = sqlx::query_scalar(
            "INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT i,'season',p,v FROM unnest($1::int[],$2::text[],$3::text[]) w(i,p,v)
             ON CONFLICT DO NOTHING RETURNING item_id",
        )
        .bind(owner)
        .bind(providers)
        .bind(values)
        .fetch_all(&mut **tx)
        .await?;
        if !named.is_empty() {
            items::changed_many(tx, &named).await?;
        }
        changed += named.len() as u64;
    }
    if item.kind == "show" {
        changed += super::anime::spread::whole(tx, item.id, links).await?;
    }
    Ok(changed)
}

/// The episodes of an entry that its answer can place by their number. Each
/// entry counts from one, so a number that two of them use needs the date of the
/// episode that stands there. The regular episodes belong to the season that
/// holds the entry, whose number comes back too. Beside those that another
/// provider lists, there or on the same days in another season, or without such
/// a season, none is added.
async fn placeable<'a>(
    tx: &mut Tx<'_>,
    show: &Subject<'_>,
    episodes: &[&'a Link],
    siblings: &[Link],
) -> Result<(Vec<&'a Link>, i32)> {
    fn special(link: &Link) -> Option<&str> {
        let place = link.placements.first()?;
        (link.role.as_deref() == Some("special")).then_some(place.episode.as_str())
    }
    let entry = episodes
        .iter()
        .find_map(|l| l.external_ids.get("anidb_parent"));
    let taken: BTreeSet<&str> = siblings.iter().filter_map(special).collect();
    let dated: Vec<(i32, Option<String>)> = sqlx::query_as(
        "SELECT e.number,i.date FROM episodes e JOIN seasons s ON s.item_id=e.season_id
         JOIN items i ON i.id=e.item_id WHERE s.show_id=$1 AND s.number=0",
    )
    .bind(show.id)
    .fetch_all(&mut **tx)
    .await?;
    let same_day = |link: &Link, number: &str| {
        let number = number.trim_start_matches(char::is_alphabetic).parse().ok();
        let date = day(link.date.as_deref());
        date.is_some() && dated.iter().any(|d| Some(d.0) == number && d.1 == date)
    };
    let days: Vec<&str> = episodes
        .iter()
        .filter(|l| l.role.as_deref() == Some("regular"))
        .filter_map(|l| l.date.as_deref())
        .collect();
    // The season, also by the one that TheXEM maps to its number, the numbers in
    // it that are known, and whether new ones may come. In a season of two
    // entries a number says nothing.
    let (home, held, adds, own): (i32, Vec<i32>, bool, bool) = sqlx::query_as(
        "WITH own AS (SELECT s.item_id,s.number FROM seasons s
             JOIN seasons m ON m.show_id=s.show_id AND abs(m.number)=s.number
             JOIN external_ids x ON x.item_id=m.item_id AND x.provider='anidb' AND x.value=$2
             WHERE s.show_id=$1 AND s.number>0 ORDER BY s.number LIMIT 1),
           home AS (SELECT * FROM own UNION ALL
             SELECT item_id,number FROM seasons
             WHERE show_id=$1 AND number=1 AND NOT EXISTS (SELECT FROM own))
         SELECT coalesce((SELECT number FROM home),1),
           array(SELECT number FROM episodes WHERE season_id IN (SELECT item_id FROM home)),
           ($3 OR EXISTS (SELECT FROM own))
           AND (SELECT count(*) FROM external_ids x JOIN home ON home.item_id=x.item_id
                WHERE x.provider='anidb')<2
           AND NOT EXISTS (SELECT FROM episodes e JOIN external_ids x ON x.item_id=e.item_id
             WHERE e.season_id IN (SELECT item_id FROM home)
               AND x.provider NOT IN ('anidb','season'))
           AND 2*(SELECT count(DISTINCT i.date) FROM seasons s
             JOIN episodes e ON e.season_id=s.item_id JOIN items i ON i.id=e.item_id
             WHERE s.show_id=$1 AND s.number>0 AND i.date=ANY($4)
               AND s.item_id NOT IN (SELECT item_id FROM home)
               AND EXISTS (SELECT FROM external_ids x WHERE x.item_id=e.item_id
                 AND x.provider NOT IN ('anidb','season')))
             <=(SELECT count(DISTINCT d) FROM unnest($4) d),
           EXISTS (SELECT FROM own)",
    )
    .bind(show.id)
    .bind(entry)
    .bind(!siblings.iter().any(|l| l.relation == "episode"))
    .bind(days)
    .fetch_one(&mut **tx)
    .await?;
    // Without a season of its own, one that begins elsewhere has other numbers.
    let elsewhere = match entry {
        Some(entry) if !own => super::anime_sources::saved(tx, show.id)
            .await?
            .is_some_and(|(_, lists)| super::anime::spread::elsewhere(&lists.links, entry)),
        _ => false,
    };
    let fits = |link: &Link| match link.role.as_deref() {
        Some("special") => {
            special(link).is_some_and(|number| !taken.contains(number) || same_day(link, number))
        }
        Some("regular") if elsewhere => false,
        Some("regular") => {
            adds || link
                .placements
                .first()
                .and_then(|p| p.episode.parse().ok())
                .is_some_and(|number| held.contains(&number))
        }
        Some(_) => false,
        None => true,
    };
    let placed = episodes.iter().copied().filter(|l| fits(l)).collect();
    Ok((placed, home))
}

/// Specials that found no place in season 0 stay as items of their own, so that
/// a later answer can place them by their ID.
async fn loose_specials(tx: &mut Tx<'_>, provider: &str, episodes: &[&Link]) -> Result<u64> {
    let specials: Vec<(&Link, [(&str, &str); 1])> = episodes
        .iter()
        .filter(|l| matches!(l.role.as_deref(), Some("special" | "other")))
        .filter_map(|l| {
            let target = l.target.as_ref()?;
            Some((*l, [(target.scheme.as_str(), target.value.as_str())]))
        })
        .collect();
    let wanted: Vec<(&str, &[(&str, &str)])> = specials
        .iter()
        .map(|(link, id)| (link.title.as_str(), &id[..]))
        .collect();
    let found = items::find_or_create_many(tx, "episode", &wanted).await?;
    let links = found.into_iter().zip(specials.iter().map(|s| s.0));
    named(tx, provider, links).await
}

/// The names that a provider gives the entries of a show. They belong to the
/// season or the title of its own that holds the entry, so that a show is not
/// called by its third season. The first season, or the only entry, names the
/// show too. A season that TheXEM shows has its number below zero.
async fn entry_names<'a>(
    tx: &mut Tx<'_>,
    show: &Subject<'_>,
    links: impl Iterator<Item = &'a Link>,
) -> Result<u64> {
    // (entry, language, type, title)
    let mut wanted = BTreeSet::<(&str, &str, &str, &str)>::new();
    for link in links.filter(|l| l.relation == "entry_title") {
        let Some(target) = &link.target else {
            continue;
        };
        let entry = target.value.as_str();
        for (tag, title) in &link.titles {
            let tag = if tag == "und" { "" } else { tag };
            wanted.insert((entry, tag, "translation", title));
        }
        if !link.titles.values().any(|title| *title == link.title) {
            wanted.insert((entry, "", "alias", &link.title));
        }
    }
    wanted.retain(|w| !w.3.trim().is_empty());
    if wanted.is_empty() {
        return Ok(0);
    }
    let known = languages(tx, wanted.iter().map(|w| w.1)).await?;
    let changed: Vec<i32> = sqlx::query_scalar(
        "WITH said AS MATERIALIZED (
           SELECT * FROM unnest($3::text[],$4::int2[],$5::text[],$6::text[])
             w(entry,language_id,type,title)
         ), held AS MATERIALIZED (
           SELECT x.value AS entry,x.item_id FROM external_ids x
           WHERE x.kind IN ('show','season') AND x.provider='anidb'
             AND x.value IN (SELECT entry FROM said)
         ), want AS MATERIALIZED (
           SELECT DISTINCT h.item_id,s.language_id,s.type,s.title
           FROM said s JOIN held h USING(entry)
           UNION SELECT $1,s.language_id,s.type,s.title FROM said s
           WHERE (SELECT count(DISTINCT entry) FROM said)=1
              OR s.entry IN (SELECT h.entry FROM held h JOIN seasons n ON n.item_id=h.item_id
                             WHERE n.show_id=$1 AND n.number IN (1,-1))
         ), del AS (
           DELETE FROM titles t WHERE t.provider=$2
             AND t.item_id IN (SELECT item_id FROM held UNION SELECT $1)
             AND NOT EXISTS (SELECT FROM want w WHERE w.item_id=t.item_id AND w.type=t.type
               AND w.title=t.title AND w.language_id IS NOT DISTINCT FROM t.language_id)
           RETURNING item_id
         ), ins AS (
           INSERT INTO titles(item_id,language_id,position,is_primary,provider,type,title)
           SELECT w.item_id,w.language_id,1,w.type='translation',$2,w.type,w.title FROM want w
           WHERE NOT EXISTS (SELECT FROM titles t WHERE t.item_id=w.item_id AND t.provider=$2
             AND t.type=w.type AND t.title=w.title
             AND t.language_id IS NOT DISTINCT FROM w.language_id)
           RETURNING item_id
         )
         SELECT item_id FROM del UNION SELECT item_id FROM ins",
    )
    .bind(show.id)
    .bind(show.provider)
    .bind(wanted.iter().map(|w| w.0).collect::<Vec<_>>())
    .bind(
        wanted
            .iter()
            .map(|w| known.get(w.1).copied())
            .collect::<Vec<_>>(),
    )
    .bind(wanted.iter().map(|w| w.2).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.3).collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    let others: Vec<i32> = changed
        .iter()
        .copied()
        .filter(|id| *id != show.id)
        .collect();
    if !others.is_empty() {
        items::changed_many(tx, &others).await?;
    }
    Ok(changed.len() as u64)
}

/// Names of episodes in another language, from TVDB's translation pages.
pub(super) async fn translated(tx: &mut Tx<'_>, language: &str, links: &[Link]) -> Result<u64> {
    let (mut values, mut titles, mut overviews) = (Vec::new(), Vec::new(), Vec::new());
    for link in links.iter().filter(|l| l.relation == "translation") {
        if let Some(target) = &link.target {
            values.push(target.value.as_str());
            titles.push(link.title.as_str());
            overviews.push(link.overview.as_deref());
        }
    }
    if values.is_empty() || language == "und" {
        return Ok(0);
    }
    let language = term(tx, "language", language).await?;
    let changed: Vec<i32> = sqlx::query_scalar(
        "WITH want AS (
           SELECT x.item_id,w.title,w.overview
           FROM unnest($2::text[],$3::text[],$4::text[]) w(value,title,overview)
           JOIN external_ids x ON x.kind='episode' AND x.provider='tvdb' AND x.value=w.value
         ), renamed AS (
           INSERT INTO titles(item_id,language_id,position,is_primary,provider,type,title)
           SELECT item_id,$1,1,true,'tvdb','translation',title FROM want w WHERE title<>''
             AND NOT EXISTS (SELECT FROM titles t WHERE t.item_id=w.item_id AND t.provider='tvdb'
               AND t.type='translation' AND t.title=w.title AND t.language_id=$1)
           RETURNING item_id
         ), described AS (
           INSERT INTO descriptions(item_id,language_id,provider,type,text)
           SELECT item_id,$1,'tvdb','overview',overview FROM want w WHERE overview<>''
             AND NOT EXISTS (SELECT FROM descriptions d WHERE d.item_id=w.item_id
               AND d.provider='tvdb' AND d.type='overview' AND d.language_id=$1
               AND d.text=w.overview)
           ON CONFLICT (item_id,provider,type,language_id) DO UPDATE SET text=excluded.text
             WHERE descriptions.text<>excluded.text
           RETURNING item_id
         )
         SELECT item_id FROM renamed UNION SELECT item_id FROM described",
    )
    .bind(language)
    .bind(values)
    .bind(titles)
    .bind(overviews)
    .fetch_all(&mut **tx)
    .await?;
    if !changed.is_empty() {
        choose(tx, &changed).await?;
        items::changed_many(tx, &changed).await?;
    }
    Ok(changed.len() as u64)
}

/// Seasons that only TVDB's aired order has, with their episodes. A season that
/// two episodes claim one number of is left out.
async fn aired_seasons(tx: &mut Tx<'_>, item: &Subject<'_>, links: &[Link]) -> Result<u64> {
    let mut groups = BTreeMap::<i32, BTreeMap<i32, Link>>::new();
    let mut ambiguous = BTreeSet::new();
    let mut seen = BTreeMap::new();
    for link in links {
        if link.relation != "placement" {
            continue;
        }
        let Some(target) = link.target.as_ref().filter(|t| t.scheme == "tvdb") else {
            continue;
        };
        let Some(place) = link.placements.iter().find(|p| p.scheme == "tvdb") else {
            continue;
        };
        let Ok(number) = place.episode.parse::<i32>() else {
            continue;
        };
        if number < 1 || place.season < 0 {
            continue;
        }
        if let Some(old) = seen.insert(&target.value, place.season) {
            ambiguous.extend([old, place.season]);
        }
        let mut episode = link.clone();
        episode.position = Some(number);
        if groups
            .entry(place.season)
            .or_default()
            .insert(number, episode)
            .is_some()
        {
            ambiguous.insert(place.season);
        }
    }
    groups.retain(|number, _| !ambiguous.contains(number));
    if groups.is_empty() || groups.len() > 128 {
        return Ok(0);
    }
    // Seasons that another provider numbers stay as that provider lists them.
    let held: Vec<i32> = sqlx::query_scalar(
        "SELECT s.number FROM seasons s WHERE s.show_id=$1 AND EXISTS (
           SELECT FROM external_ids x WHERE x.item_id=s.item_id AND x.kind='season'
             AND x.provider NOT IN ('tvdb','show'))",
    )
    .bind(item.id)
    .fetch_all(&mut **tx)
    .await?;
    groups.retain(|number, _| !held.contains(number));
    let wanted: Vec<(i32, Option<&Link>)> = groups.keys().map(|&n| (n, None)).collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let found = seasons(tx, item.provider, item.id, &wanted).await?;
    let mut changed = 0;
    for (number, group) in &groups {
        if let Some(&season) = found.get(number) {
            let listed: Vec<&Link> = group.values().collect();
            changed += episodes(tx, item.provider, season, &listed).await?;
        }
    }
    Ok(changed)
}

/// Where each link goes.
async fn links(
    tx: &mut Tx<'_>,
    item: &Subject<'_>,
    facts: &Facts,
    siblings: &[Link],
) -> Result<u64> {
    let mut people = Vec::new();
    let mut credited = Vec::new();
    let mut firms = Vec::new();
    let mut episodes_of = Vec::new();
    let mut seasons_of = Vec::new();
    let mut collections = Vec::new();
    let mut members = Vec::new();
    // Relations by type and the kind of their target.
    let mut related = BTreeMap::<(String, &str), Vec<&Link>>::new();
    let others = siblings
        .iter()
        .filter(|l| !matches!(l.relation.as_str(), "episode" | "entry_title"));
    for link in facts.links.iter().chain(others) {
        match link.relation.as_str() {
            "cast" | "crew" | "guest_stars" | "creator" => people.push(link),
            "filmography" => credited.push(link),
            "studio" | "network" | "publisher" => firms.push(link),
            "episode" => episodes_of.push(link),
            "season" => seasons_of.push(link),
            "collection" => collections.push(link),
            "member" if item.kind == "collection" => members.push(link),
            // Stored by their own steps.
            "video" | "url" | "placement" | "cour" | "entry_title" | "artist_credit"
            | "release_group" | "release" | "top_track" | "track" | "source_season"
            | "translation" => {}
            relation => {
                let Some(target) = &link.target else {
                    continue;
                };
                let relation = match &link.role {
                    Some(role) if relation == "related_anime" => format!("related:{role}"),
                    _ => relation.to_owned(),
                };
                // One list can name both, and each is a show.
                let kind = match target.kind.as_str() {
                    "anime_entry" | "anime" | "tv" => "show",
                    other => other,
                };
                related.entry((relation, kind)).or_default().push(link);
            }
        }
    }
    let mut changed = credits(tx, item, &people).await?;
    changed += filmography(tx, item, &credited).await?;
    changed += companies(tx, item, &firms).await?;
    if !collections.is_empty() {
        let found = mention(tx, item.provider, "collection", &collections).await?;
        changed += relate(tx, item, "member", &found, true, false).await?;
    }
    if !members.is_empty() {
        let found = mention(tx, item.provider, "movie", &members).await?;
        changed += relate(tx, item, "member", &found, false, item.full).await?;
    }
    // One type can point to more than one kind; only a single kind replaces.
    let mut types = BTreeMap::<&str, usize>::new();
    for (relation, _) in related.keys() {
        *types.entry(relation).or_default() += 1;
    }
    for ((relation, kind), of) in &related {
        if !matches!(
            items::kind(kind),
            "movie"
                | "show"
                | "person"
                | "artist"
                | "album"
                | "release"
                | "song"
                | "work"
                | "label"
        ) {
            continue;
        }
        let found = mention(tx, item.provider, kind, of).await?;
        // A store's list of an artist's releases says what each one is.
        if *kind == "release" {
            changed += release_types(tx, &found).await?;
        }
        if *kind == "show" {
            mark_shows(tx, &found).await?;
        }
        let complete = item.full && types[relation.as_str()] == 1;
        changed += relate(tx, item, relation, &found, false, complete).await?;
    }
    if item.kind == "show" && !seasons_of.is_empty() {
        let wanted: Vec<(i32, Option<&Link>)> = seasons_of
            .iter()
            .filter_map(|l| Some((l.position?, Some(*l))))
            .collect();
        seasons(tx, item.provider, item.id, &wanted).await?;
    }
    if !episodes_of.is_empty() {
        if item.kind == "season" {
            let moved = episodes(tx, item.provider, item.id, &episodes_of).await?;
            // Whoever follows the show learns of a new episode or a new date.
            if moved > 0 {
                let show: Option<i32> =
                    sqlx::query_scalar("SELECT show_id FROM seasons WHERE item_id=$1")
                        .bind(item.id)
                        .fetch_optional(&mut **tx)
                        .await?;
                if let Some(show) = show {
                    items::changed(tx, show).await?;
                }
            }
            changed += moved;
        } else if item.kind == "show" {
            // AniDB lists the episodes of an entry without seasons: the regular
            // ones go to the season of the entry, the specials to season 0.
            let mut by_season = BTreeMap::<i32, Vec<Link>>::new();
            let (placed, home) = placeable(tx, item, &episodes_of, siblings).await?;
            for link in placed {
                let Some(place) = link.placements.first() else {
                    continue;
                };
                let number = place.absolute.as_deref().unwrap_or(&place.episode);
                let Ok(number) = number.trim_start_matches(char::is_alphabetic).parse() else {
                    continue;
                };
                let mut link = link.clone();
                link.position = Some(number);
                let season = if place.season == 0 { 0 } else { home };
                by_season.entry(season).or_default().push(link);
            }
            if !by_season.is_empty() {
                let wanted: Vec<(i32, Option<&Link>)> =
                    by_season.keys().map(|&n| (n, None)).collect();
                let found = seasons(tx, item.provider, item.id, &wanted).await?;
                for (number, links) in &by_season {
                    if let Some(&season) = found.get(number) {
                        changed +=
                            episodes(tx, item.provider, season, &links.iter().collect::<Vec<_>>())
                                .await?;
                    }
                }
            }
            changed +=
                super::anime::spread::episodes(tx, item.id, item.provider, &episodes_of).await?;
            changed += loose_specials(tx, item.provider, &episodes_of).await?;
        }
    }
    if item.kind == "release"
        && let Some(said) = facts.release_type.as_deref()
        && let Some(name) = store_type(facts.title.as_deref().unwrap_or(""), Some(said))
    {
        changed += set_release_types(tx, vec![item.id], vec![name]).await?;
    }
    changed += numbering(tx, item, &facts.links).await?;
    changed += discography(tx, item, &facts.links).await?;
    Ok(changed)
}

async fn watch_offers(
    tx: &mut Tx<'_>,
    item: &Subject<'_>,
    watch: &WatchAvailability,
) -> Result<u64> {
    let services: Vec<Link> = watch
        .providers
        .iter()
        .map(|(id, service)| Link {
            title: service.name.clone(),
            image: service.logo_path.clone(),
            target: Some(Reference {
                kind: "company".into(),
                scheme: "tmdb_watch".into(),
                value: id.clone(),
            }),
            ..Default::default()
        })
        .collect();
    let found = mention(
        tx,
        item.provider,
        "company",
        &services.iter().collect::<Vec<_>>(),
    )
    .await?;
    let companies: HashMap<&str, i32> = found
        .iter()
        .filter_map(|(link, id)| Some((link.target.as_ref()?.value.as_str(), *id)))
        .collect();
    let (mut country, mut company, mut kind, mut position, mut url) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (region, offers) in &watch.regions {
        let region_id = term(tx, "country", region).await?;
        for (category, ids) in &offers.offers {
            let category = match category.as_str() {
                "stream" => "subscription",
                other => other,
            };
            for (i, id) in ids.iter().enumerate() {
                if let Some(&found) = companies.get(id.as_str()) {
                    country.push(region_id);
                    company.push(found);
                    kind.push(category);
                    position.push(i as i16);
                    url.push(offers.url.as_str());
                }
            }
        }
    }
    if country.is_empty() {
        return Ok(0);
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH want AS (
           SELECT * FROM unnest($3::int2[],$4::int[],$5::text[],$6::int2[],$7::text[])
             w(country_id,company_id,type,position,url)
         ), del AS (
           DELETE FROM watch_offers o WHERE o.item_id=$1 AND o.provider=$2
             AND NOT EXISTS (SELECT FROM want w WHERE (w.country_id,w.company_id,w.type)
               =(o.country_id,o.company_id,o.type)) RETURNING 1
         ), up AS (
           INSERT INTO watch_offers(item_id,provider,country_id,company_id,type,position,url)
           SELECT $1,$2,w.* FROM want w
           WHERE NOT EXISTS (SELECT FROM watch_offers o WHERE o.item_id=$1
             AND o.country_id=w.country_id AND o.type=w.type AND o.company_id=w.company_id
             AND (o.position,o.url) IS NOT DISTINCT FROM (w.position,w.url))
           ON CONFLICT (item_id,country_id,type,company_id) DO UPDATE
             SET position=excluded.position,url=excluded.url
             WHERE (watch_offers.position,watch_offers.url) IS DISTINCT FROM (excluded.position,excluded.url)
           RETURNING 1
         ) SELECT (SELECT count(*) FROM del)+(SELECT count(*) FROM up)",
    )
    .bind(item.id)
    .bind(item.provider)
    .bind(country)
    .bind(company)
    .bind(kind)
    .bind(position)
    .bind(url)
    .fetch_one(&mut **tx)
    .await?;
    Ok(changed as u64)
}

/// The values of `items` that an answer states directly.
async fn chosen(tx: &mut Tx<'_>, item: &Subject<'_>, facts: &Facts) -> Result<u64> {
    if item.music {
        return Ok(0);
    }
    let popularity = match &facts.detail {
        Some(Detail::Movie(f)) => f.popularity,
        Some(Detail::Person(p)) => p.popularity,
        // Counts are not stored. They only rank what has no popularity.
        _ => ["lastfm.listeners", "deezer.fans", "lastfm.playcount"]
            .iter()
            .find_map(|key| facts.metrics.get(*key))
            .map(|n| *n as f64),
    };
    let (sort_title, disambiguation) = match &facts.detail {
        Some(Detail::Artist(a)) => (a.sort_name.as_deref(), a.disambiguation.as_deref()),
        Some(Detail::ReleaseGroup(a)) => (None, a.disambiguation.as_deref()),
        Some(Detail::Recording(r)) => (None, r.disambiguation.as_deref()),
        _ => (None, None),
    };
    // The name follows the English or untagged answer; another language only
    // names an item that had none.
    let title = facts
        .title
        .as_deref()
        .filter(|t| item.full && !t.trim().is_empty());
    let date = day(facts.date.as_deref());
    let popularity = popularity.map(|p| p as f32);
    // Most answers say what is saved. Then nothing is sent.
    let held = &item.saved;
    let same_title = !item.leads || title.is_none_or(|t| t == held.title);
    let same_date = match &date {
        Some(date) => held.date.as_ref() == Some(date) || !item.leads && held.date.is_some(),
        None => true,
    };
    let same_popularity = match popularity {
        Some(p) => held.popularity == Some(p) || !item.leads && held.popularity.is_some(),
        None => true,
    };
    if same_title
        && same_date
        && same_popularity
        && (held.sort_title.is_some() || sort_title.is_none())
        && (held.disambiguation.is_some() || disambiguation.is_none())
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE items SET
           title=CASE WHEN $2 THEN coalesce($3,title) ELSE title END,
           date=CASE WHEN $2 THEN coalesce($4,date) ELSE coalesce(date,$4) END,
           popularity=CASE WHEN $2 THEN coalesce($5,popularity) ELSE coalesce(popularity,$5) END,
           sort_title=coalesce(sort_title,$6),disambiguation=coalesce(disambiguation,$7)
         WHERE id=$1 AND (title,date,popularity,sort_title,disambiguation) IS DISTINCT FROM (
           CASE WHEN $2 THEN coalesce($3,title) ELSE title END,
           CASE WHEN $2 THEN coalesce($4,date) ELSE coalesce(date,$4) END,
           CASE WHEN $2 THEN coalesce($5,popularity) ELSE coalesce(popularity,$5) END,
           coalesce(sort_title,$6),coalesce(disambiguation,$7))",
    )
    .bind(item.id)
    .bind(item.leads)
    .bind(title)
    .bind(date)
    .bind(popularity)
    .bind(sort_title)
    .bind(disambiguation)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// Pick the overview, picture and number of votes of items from their rows. A value that
/// no row offers stays as it is.
pub(crate) async fn choose(tx: &mut Tx<'_>, ids: &[i32]) -> Result<()> {
    sqlx::query(
        "WITH picked AS (
           SELECT i.id,
             (SELECT d.id FROM descriptions d LEFT JOIN terms l ON l.id=d.language_id
              WHERE d.item_id=i.id AND d.type IN ('overview','biography')
              ORDER BY d.provider=ANY($4),coalesce(l.code='en' OR l.code LIKE 'en-%',true) DESC,
                array_position($2,d.provider),d.id LIMIT 1) AS overview,
             (SELECT a.id FROM artwork a LEFT JOIN terms l ON l.id=a.language_id
              WHERE a.item_id=i.id
              ORDER BY a.provider=ANY($4),array_position($3,a.type),array_position($2,a.provider),
                coalesce(l.code='en' OR l.code LIKE 'en-%',true) DESC,a.likes DESC NULLS LAST,
                coalesce(a.width,0)::bigint*coalesce(a.height,0) DESC,a.position,a.id
              LIMIT 1) AS image,
             r.votes
           FROM items i LEFT JOIN LATERAL (
             SELECT votes FROM ratings
             WHERE item_id=i.id ORDER BY array_position($2,provider),votes DESC NULLS LAST,site
             LIMIT 1) r ON true
           WHERE i.id=ANY($1)
         )
         UPDATE items i SET overview_id=coalesce(p.overview,i.overview_id),
           image_id=coalesce(p.image,i.image_id),
           votes=coalesce(p.votes,i.votes)
         FROM picked p WHERE i.id=p.id AND (i.overview_id,i.image_id,i.votes)
           IS DISTINCT FROM (coalesce(p.overview,i.overview_id),coalesce(p.image,i.image_id),
             coalesce(p.votes,i.votes))",
    )
    .bind(ids)
    .bind(TRUST)
    .bind(PICTURES)
    .bind(BEHIND)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
