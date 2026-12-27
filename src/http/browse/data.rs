//! What lists and breadcrumbs show of a record. A list picks its IDs first and
//! then reads the few fields of that page, never whole records.
use super::kept::Kept;
use crate::{
    catalog::{
        self,
        model::{Detail, Image, Rating},
    },
    musicbrainz::{ArtistPreview, Mirror},
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

/// Bounded counts stop here.
const COUNTED: i64 = 10_000;
/// The most of one kind that a search returns.
const FOUND: i64 = 200;
/// Items of albums and songs that a genre or provider list sorts among.
const SAMPLE: i64 = 5_000;

pub struct Tile {
    pub id: Uuid,
    pub artist_preview: ArtistPreview,
    pub kind: String,
    pub title: String,
    pub year: Option<String>,
    pub sort_date: Option<String>,
    /// The short line that the kind of record adds, such as a running time.
    pub summary: Option<String>,
    pub popularity: Option<f64>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub ratings: Vec<Rating>,
    pub art: Vec<Image>,
    pub providers: i64,
    pub total: i64,
}

impl Tile {
    pub(super) fn summary(&self) -> Option<String> {
        self.summary.clone()
    }
    pub(super) fn popularity(&self) -> f64 {
        self.popularity.unwrap_or_default()
    }
    pub(super) fn href(&self) -> String {
        format!("/catalog/{}", self.id)
    }
}

/// The kind of the API, for an item `i`. It needs `shows` joined as `sh`.
const API_KIND: &str = "CASE i.kind::text
    WHEN 'show' THEN CASE WHEN sh.anime THEN 'anime' ELSE 'tv' END
    WHEN 'album' THEN 'release_group' WHEN 'song' THEN 'recording'
    WHEN 'book' THEN CASE WHEN bk.format='audiobook' THEN 'audiobook' ELSE 'book' END
    ELSE i.kind::text END";

#[derive(sqlx::FromRow)]
struct Head {
    id: i32,
    uuid: Uuid,
    kind: String,
    title: String,
    date: Option<String>,
    popularity: Option<f64>,
    overview: Option<String>,
    runtime: Option<i32>,
    seasons: Option<i32>,
    text: Option<String>,
    length_ms: Option<i32>,
    latest: Option<String>,
    genres: Vec<String>,
    providers: i64,
}

fn heads() -> String {
    let answered = crate::sources::has_answer!("q");
    format!(
        "SELECT i.id,i.uuid,{API_KIND} AS kind,i.title,i.date,i.popularity::float8 AS popularity,
          d.text AS overview,m.runtime_minutes AS runtime,sh.season_count AS seasons,
          coalesce(area.title,dep.name,country.code,
            (SELECT p.title FROM credits c JOIN terms j ON j.id=c.job_id AND j.code='author'
               JOIN items p ON p.id=c.person_id WHERE c.item_id=i.id AND i.kind='book'
               ORDER BY c.position LIMIT 1)) AS text,
          nullif(s.length_ms,-1) AS length_ms,a.latest_release AS latest,
          ARRAY(SELECT g.name FROM item_genres ig JOIN genres g ON g.id=ig.genre_id
            WHERE ig.item_id=i.id AND g.type='genre'
            GROUP BY g.name ORDER BY min(ig.position),g.name LIMIT 8) AS genres,
          (SELECT count(DISTINCT q.provider) FROM sources q
             WHERE q.item_id=i.id AND {answered})
            +(SELECT count(*) FROM musicbrainz_records r WHERE r.item_id=i.id) AS providers
        FROM unnest($1::int[]) WITH ORDINALITY x(id,n)
        JOIN items i ON i.id=x.id
        LEFT JOIN descriptions d ON d.id=i.overview_id
        LEFT JOIN movies m ON m.item_id=i.id
        LEFT JOIN shows sh ON sh.item_id=i.id
        LEFT JOIN books bk ON bk.item_id=i.id
        LEFT JOIN songs s ON s.item_id=i.id
        LEFT JOIN artists a ON a.item_id=i.id
        LEFT JOIN items area ON area.id=a.area_id
        LEFT JOIN people pe ON pe.item_id=i.id
        LEFT JOIN terms dep ON dep.id=pe.department_id
        LEFT JOIN releases re ON re.item_id=i.id
        LEFT JOIN terms country ON country.id=re.country_id
        ORDER BY x.n"
    )
}

#[derive(sqlx::FromRow)]
pub(super) struct Picture {
    item: i32,
    provider: String,
    r#type: String,
    url: String,
    thumbnail_url: Option<String>,
    language: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    likes: Option<i32>,
}

impl Picture {
    fn image(self) -> Image {
        let size = |n: Option<i32>| n.and_then(|n| u32::try_from(n).ok());
        Image {
            id: hex::encode(Sha256::digest(format!(
                "{}|{}|{}",
                self.provider, self.r#type, self.url
            ))),
            source: self.provider,
            category: self.r#type,
            path: self.url,
            thumbnail: self.thumbnail_url,
            language: self.language,
            width: size(self.width),
            height: size(self.height),
            likes: size(self.likes),
            votes: None,
            score: None,
        }
    }
}

/// The best few images of each type that a list or a hero shows.
const ART: &str = "
SELECT x.id AS item,a.provider,a.type,a.url,a.thumbnail_url,l.code AS language,
  a.width,a.height,a.likes
FROM unnest($1::int[]) x(id)
CROSS JOIN LATERAL (
  SELECT a.*,row_number() OVER (PARTITION BY a.type ORDER BY
      (a.id IS NOT DISTINCT FROM (SELECT image_id FROM items WHERE id=x.id)) DESC,
      a.likes DESC NULLS LAST,a.position,a.id) AS n
  FROM artwork a WHERE a.item_id=x.id AND a.type = ANY(ARRAY['poster','movieposter','tvposter',
    'front','cover','profile','artistthumb','still','entry_poster','backdrop','showbackground',
    'moviebackground','artistbackground','logo','clearlogo','hdmovielogo','movielogo','hdtvlogo',
    'tvlogo','musiclogo','hdmusiclogo'])
) a
LEFT JOIN terms l ON l.id=a.language_id
WHERE a.n<=2";

async fn art(pool: &PgPool, items: &[i32]) -> sqlx::Result<HashMap<i32, Vec<Image>>> {
    let rows: Vec<Picture> = sqlx::query_as(ART).bind(items).fetch_all(pool).await?;
    let mut out = HashMap::<_, Vec<_>>::new();
    for row in rows {
        out.entry(row.item).or_default().push(row.image());
    }
    Ok(out)
}

/// The images of one record, by its public ID.
pub(super) async fn images(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Image>> {
    let item: Option<i32> = sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(match item {
        Some(item) => art(pool, &[item]).await?.remove(&item).unwrap_or_default(),
        None => Vec::new(),
    })
}

/// The tiles of these items, in this order, in three statements.
pub(super) async fn load(pool: &PgPool, items: &[i32], total: i64) -> Result<Vec<Tile>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let sql = heads();
    let rows = async {
        sqlx::query_as::<_, Head>(AssertSqlSafe(sql))
            .bind(items)
            .fetch_all(pool)
            .await
    };
    let ratings = async {
        sqlx::query_as::<_, (i32, String, String, f32, f32, Option<i32>)>(
            "SELECT item_id,provider,site,value,scale,votes FROM ratings
             WHERE item_id=ANY($1) ORDER BY item_id,provider,site",
        )
        .bind(items)
        .fetch_all(pool)
        .await
    };
    let (rows, ratings, mut pictures) = tokio::try_join!(rows, ratings, art(pool, items))?;
    let mut scores = HashMap::<i32, Vec<Rating>>::new();
    for (item, source, system, value, scale, votes) in ratings {
        // Through text, so that 7.8 does not become 7.800000190734863.
        let exact = |v: f32| v.to_string().parse().unwrap_or(f64::from(v));
        scores.entry(item).or_default().push(Rating {
            source,
            system,
            value: exact(value),
            scale: exact(scale),
            votes: votes.and_then(|n| u64::try_from(n).ok()),
        });
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            let summary = match row.kind.as_str() {
                "movie" => row.runtime.map(super::time),
                "tv" | "anime" => row.seasons.map(|n| super::plural(n, "season")),
                "recording" => row.length_ms.map(|ms| super::duration(ms.into())),
                _ => row
                    .text
                    .map(|t| if t == "XW" { "Worldwide".into() } else { t }),
            };
            // An artist is shown with the year of their latest release.
            let date = if row.kind == "artist" {
                row.latest.or(row.date)
            } else {
                row.date
            };
            Tile {
                id: row.uuid,
                artist_preview: ArtistPreview::default(),
                year: date.as_deref().and_then(|d| d.get(..4)).map(str::to_owned),
                sort_date: date,
                summary,
                popularity: row.popularity,
                overview: row.overview,
                genres: row.genres,
                ratings: scores.remove(&row.id).unwrap_or_default(),
                art: pictures.remove(&row.id).unwrap_or_default(),
                providers: row.providers,
                total,
                title: row.title,
                kind: row.kind,
            }
        })
        .collect())
}

/// How many items there are of each kind, by its name in the API. Small kinds
/// are counted. Songs and albums are far too many for that, so these are what
/// the statistics of the database say.
pub(super) async fn totals(pool: &PgPool) -> sqlx::Result<Arc<HashMap<String, i64>>> {
    static KEPT: Kept<HashMap<String, i64>> = Kept::new();
    // In a small catalogue nothing has to be kept, and new titles show at once.
    let small: bool = sqlx::query_scalar("SELECT pg_relation_size('heya.items')<32*1024*1024")
        .fetch_one(pool)
        .await?;
    let pool = pool.clone();
    if small {
        return count(pool, true).await.map(Arc::new);
    }
    KEPT.get(count(pool, false)).await
}

async fn count(pool: PgPool, every: bool) -> sqlx::Result<HashMap<String, i64>> {
    // A kind that is rare beside millions of songs is not in the statistics.
    let counted = if every {
        ""
    } else {
        " WHERE kind IN ('movie','show','collection','book')"
    };
    let exact: Vec<(String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT kind::text,count(*) FROM items{counted} GROUP BY kind
         UNION ALL SELECT 'anime',count(*) FROM shows WHERE anime"
    )))
    .fetch_all(&pool)
    .await?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT v.kind,(v.share*greatest(c.reltuples,0))::bigint
         FROM pg_stats s
         JOIN pg_class c ON c.oid='heya.items'::regclass
         CROSS JOIN LATERAL unnest(s.most_common_vals::text::text[],s.most_common_freqs)
           AS v(kind,share)
         WHERE s.schemaname='heya' AND s.tablename='items' AND s.attname='kind'",
    )
    .fetch_all(&pool)
    .await?;
    let mut out: HashMap<String, i64> = if every {
        HashMap::new()
    } else {
        rows.into_iter().collect()
    };
    out.extend(exact);
    let anime = out.get("anime").copied().unwrap_or_default();
    let shows = out.remove("show").unwrap_or_default();
    out.insert("tv".into(), (shows - anime).max(0));
    for (from, to) in [("album", "release_group"), ("song", "recording")] {
        if let Some(n) = out.remove(from) {
            out.insert(to.into(), n);
        }
    }
    Ok(out)
}

/// The kinds that a group of the catalogue lists, in the order of "All".
pub(super) fn kinds(group: &str) -> &'static [&'static str] {
    match group {
        "movies" => &["movie"],
        "tv" => &["tv"],
        "anime" => &["anime"],
        "music" => &["artist"],
        "books" => &["book"],
        "people" => &["person"],
        "collections" => &["collection"],
        _ => &[
            "movie",
            "tv",
            "anime",
            "artist",
            "person",
            "collection",
            "book",
        ],
    }
}

/// The item kind and the condition of a kind of the API. Both come from here,
/// never from the request, so the partial indexes can be used.
fn scope(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "movie" => ("movie", ""),
        "tv" => (
            "show",
            " AND EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND NOT s.anime)",
        ),
        "anime" => (
            "show",
            " AND EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND s.anime)",
        ),
        "person" => ("person", ""),
        "collection" => ("collection", ""),
        "book" => ("book", ""),
        "release_group" => ("album", ""),
        "recording" => ("song", ""),
        _ => ("artist", ""),
    }
}

/// The order of a list of one kind, as far as an index gives it: the source
/// rows, a condition and the order.
fn ordering(kind: &str, sort: &str) -> (&'static str, &'static str, &'static str) {
    const ITEMS: &str = "items i";
    const ARTISTS: &str = "artists a JOIN items i ON i.id=a.item_id";
    let title = (ITEMS, "", "lower(i.title),i.id");
    let votes = (ITEMS, "", "i.votes DESC NULLS LAST,i.id");
    match (kind, sort) {
        (_, "title") => title,
        ("artist", "oldest") => (
            ARTISTS,
            " AND a.latest_release IS NOT NULL",
            // Every date is set here, so NULLS FIRST changes no row. It lets the
            // index be read backwards.
            "a.latest_release NULLS FIRST,a.item_id DESC",
        ),
        ("artist", _) => (ARTISTS, "", "a.latest_release DESC NULLS LAST,a.item_id"),
        // People have no date.
        ("person", _) => votes,
        (_, "newest") => (ITEMS, "", "i.date DESC NULLS LAST,i.id"),
        (_, "oldest") => (
            ITEMS,
            " AND i.date IS NOT NULL",
            "i.date NULLS FIRST,i.id DESC",
        ),
        ("collection", _) => (ITEMS, "", "i.date DESC NULLS LAST,i.id"),
        _ => votes,
    }
}

async fn page_of(
    pool: &PgPool,
    kind: &str,
    sort: &str,
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<i32>> {
    let (item, filter) = scope(kind);
    let (from, having, order) = ordering(kind, sort);
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT i.id FROM {from} WHERE i.kind='{item}'{filter}{having}
         ORDER BY {order} OFFSET $1 LIMIT $2"
    )))
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// A list of several kinds by title or date: the first of each, merged.
async fn merged(
    pool: &PgPool,
    kinds: &[&str],
    sort: &str,
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<i32>> {
    let (key, order) = match sort {
        "title" => ("lower(i.title)", "key,id"),
        "newest" => ("i.date", "key DESC NULLS LAST,id"),
        _ => ("i.date", "key NULLS LAST,id DESC"),
    };
    let branches = kinds
        .iter()
        .filter(|kind| sort == "title" || **kind != "person")
        .map(|kind| {
            let (item, filter) = scope(kind);
            let (from, having, order) = ordering(kind, sort);
            let key = if *kind == "artist" && sort != "title" {
                "a.latest_release"
            } else {
                key
            };
            format!(
                "(SELECT i.id,{key} AS key FROM {from} WHERE i.kind='{item}'{filter}{having}
                  ORDER BY {order} LIMIT $1+$2)"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT id FROM ({branches}) found ORDER BY {order} OFFSET $1 LIMIT $2"
    )))
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// A page of a list without a search, and how many it holds.
async fn listed(
    pool: &PgPool,
    group: &str,
    sort: &str,
    offset: i64,
    limit: i64,
) -> Result<(Vec<i32>, i64)> {
    let kinds = kinds(group);
    let totals = totals(pool).await?;
    let size = |kind: &str| totals.get(kind).copied().unwrap_or_default();
    let ids = if let [kind] = kinds {
        page_of(pool, kind, sort, offset, limit).await?
    } else if sort == "category" {
        // One kind after the other. Skip the kinds that lie before the page.
        let (mut skip, mut ids) = (offset, Vec::new());
        for kind in kinds {
            let n = size(kind);
            if skip >= n && n > 0 {
                skip -= n;
                continue;
            }
            ids.extend(page_of(pool, kind, sort, skip, limit - ids.len() as i64).await?);
            skip = 0;
            if ids.len() as i64 >= limit {
                break;
            }
        }
        ids
    } else {
        merged(pool, kinds, sort, offset, limit).await?
    };
    let shown = offset + ids.len() as i64;
    let total = if (ids.len() as i64) < limit {
        shown
    } else {
        kinds.iter().map(|k| size(k)).sum::<i64>().max(shown)
    };
    Ok((ids, total))
}

/// Items of these kinds by name, each kind on its own, run at the same time.
pub(super) async fn found(
    pool: &PgPool,
    query: &str,
    kinds: &[&str],
    limit: i64,
) -> Result<Vec<Vec<i32>>> {
    let mut tasks = tokio::task::JoinSet::new();
    for (i, kind) in kinds.iter().enumerate() {
        let (pool, query, kind) = (pool.clone(), query.to_owned(), (*kind).to_owned());
        tasks.spawn(async move {
            let search = catalog::find::Search {
                kind: &kind,
                query: &query,
                year: None,
                artist: None,
            };
            (i, catalog::find::search(&pool, &search, limit).await)
        });
    }
    let mut out = vec![Vec::new(); kinds.len()];
    while let Some(done) = tasks.join_next().await {
        let (i, ids) = done?;
        out[i] = ids?;
    }
    Ok(out)
}

/// One kind in a genre, the best known first.
pub(super) async fn genre(
    pool: &PgPool,
    name: &str,
    kind: &str,
    offset: i64,
    limit: i64,
) -> Result<(Vec<i32>, i64)> {
    // People have no genres. MusicBrainz names those of music; films, shows and
    // books have their own, which can share a name.
    if kind == "person" {
        return Ok((Vec::new(), 0));
    }
    let music = matches!(kind, "artist" | "release_group" | "recording");
    let (genres, used): (Vec<i32>, i64) = sqlx::query_as(AssertSqlSafe(format!(
        "WITH named AS MATERIALIZED (
           SELECT id FROM genres WHERE type='genre' AND lower(name)=$1
             AND (musicbrainz_id IS NOT NULL)=$2)
         SELECT ARRAY(SELECT id FROM named),
           (SELECT count(*) FROM (SELECT 1 FROM item_genres
              WHERE genre_id=ANY(ARRAY(SELECT id FROM named)) LIMIT {SAMPLE}) f)"
    )))
    .bind(name.to_lowercase())
    .bind(music)
    .fetch_one(pool)
    .await?;
    if genres.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let (item, filter) = scope(kind);
    let order = match kind {
        "release_group" => "i.popularity DESC NULLS LAST,i.date DESC NULLS LAST,i.id",
        "collection" => "lower(i.title),i.id",
        _ => "i.votes DESC NULLS LAST,i.id",
    };
    // A genre holds far more songs than anything else. The table of the kind
    // tells them apart without reading each item.
    let of_kind = |ids: &str| match kind {
        "movie" => format!("{ids} JOIN movies k ON k.item_id=g.item_id"),
        "tv" => format!("{ids} JOIN shows k ON k.item_id=g.item_id AND NOT k.anime"),
        "anime" => format!("{ids} JOIN shows k ON k.item_id=g.item_id AND k.anime"),
        "artist" => format!("{ids} JOIN artists a ON a.item_id=g.item_id"),
        "release_group" => format!("{ids} JOIN albums k ON k.item_id=g.item_id"),
        "recording" => format!("{ids} JOIN songs k ON k.item_id=g.item_id"),
        _ => format!("{ids} JOIN items k ON k.id=g.item_id AND k.kind='{item}'"),
    };
    // $1 the genres. An artist has all it is ordered by in its own table.
    let sql = if used < SAMPLE || kind == "release_group" {
        let from = of_kind(&format!(
            "(SELECT DISTINCT item_id FROM
               (SELECT item_id FROM item_genres WHERE genre_id=ANY($1) LIMIT {SAMPLE}) f) g"
        ));
        match kind {
            "artist" => format!(
                "SELECT a.item_id FROM {from}
                 ORDER BY a.latest_release DESC NULLS LAST,a.item_id OFFSET $2 LIMIT $3"
            ),
            _ => format!(
                "SELECT i.id FROM {from}
                 CROSS JOIN LATERAL (SELECT * FROM items i WHERE i.id=g.item_id OFFSET 0) i
                 ORDER BY {order} OFFSET $2 LIMIT $3"
            ),
        }
    } else {
        let has = |id: &str| {
            format!("EXISTS(SELECT FROM item_genres g WHERE g.item_id={id} AND g.genre_id=ANY($1))")
        };
        match kind {
            "artist" => format!(
                "SELECT a.item_id FROM artists a WHERE {}
                 ORDER BY a.latest_release DESC NULLS LAST,a.item_id OFFSET $2 LIMIT $3",
                has("a.item_id")
            ),
            _ => format!(
                "SELECT i.id FROM items i WHERE i.kind='{item}'{filter} AND {}
                 ORDER BY {order} OFFSET $2 LIMIT $3",
                has("i.id")
            ),
        }
    };
    let count = format!(
        "SELECT count(*) FROM {}",
        of_kind(&format!(
            "(SELECT DISTINCT item_id FROM
               (SELECT item_id FROM item_genres WHERE genre_id=ANY($1) LIMIT {COUNTED}) f) g"
        ))
    );
    let ids = sqlx::query_scalar::<_, i32>(AssertSqlSafe(sql))
        .bind(&genres)
        .bind(offset)
        .bind(limit)
        .fetch_all(pool);
    let counted = sqlx::query_scalar::<_, i64>(AssertSqlSafe(count))
        .bind(&genres)
        .fetch_one(pool);
    let (ids, counted) = tokio::try_join!(ids, counted)?;
    let total = if (ids.len() as i64) < limit {
        offset + ids.len() as i64
    } else {
        counted
    };
    Ok((ids, total.max(offset + limit.min(1))))
}

/// The items of one kind that a provider knows, in the order of its IDs.
async fn known_by(
    pool: &PgPool,
    provider: &str,
    kinds: &[&str],
    offset: i64,
    limit: i64,
) -> Result<(Vec<i32>, i64)> {
    let items: Vec<&str> = kinds.iter().map(|k| scope(k).0).collect();
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT x.item_id FROM unnest($1::text[]) WITH ORDINALITY k(kind,n)
         CROSS JOIN LATERAL (
           SELECT item_id,value FROM external_ids
           WHERE kind=k.kind::item_kind AND provider=$2 ORDER BY value LIMIT $3+$4) x
         ORDER BY k.n,x.value OFFSET $3 LIMIT $4",
    )
    .bind(&items)
    .bind(provider)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let total = offset + ids.len() as i64 + i64::from(ids.len() as i64 == limit);
    Ok((ids, total))
}

/// The page of the catalogue that the filters ask for.
pub(super) async fn tiles(
    pool: &PgPool,
    f: &super::Filters,
    artist_images: bool,
) -> Result<Vec<Tile>> {
    let (query, offset, limit) = (f.q.trim(), f.offset, f.limit());
    let (ids, total) = if !query.is_empty() {
        let wanted = (offset + limit).min(FOUND);
        let ids: Vec<i32> = found(pool, query, kinds(&f.group), wanted)
            .await?
            .into_iter()
            .flatten()
            .collect();
        let total = ids.len() as i64;
        let page = ids
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect();
        (page, total)
    } else if !f.genre.is_empty() {
        let (mut ids, mut total) = (Vec::new(), 0);
        for kind in kinds(&f.group) {
            let room = limit - ids.len() as i64;
            let (some, n) = genre(pool, &f.genre, kind, (offset - total).max(0), room).await?;
            ids.extend(some);
            total += n;
            if ids.len() as i64 >= limit {
                break;
            }
        }
        (ids, total)
    } else if !f.provider.is_empty() {
        known_by(pool, &f.provider, kinds(&f.group), offset, limit).await?
    } else {
        listed(pool, &f.group, &f.sort, offset, limit).await?
    };
    let mut tiles = load(pool, &ids, total).await?;
    if artist_images {
        fill_artists(pool, &mut tiles).await;
    }
    Ok(tiles)
}

// Only the displayed artists with no usable artwork need the extra batch.
pub(super) async fn fill_artists(pool: &PgPool, tiles: &mut [Tile]) {
    let artists: Vec<_> = tiles
        .iter()
        .filter(|t| t.kind == "artist" && super::cover(&t.art).is_none())
        .map(|t| t.id)
        .collect();
    if artists.is_empty() {
        return;
    }
    let hints = async {
        match Mirror::published(pool).await? {
            Some(mirror) => mirror.artist_previews(&artists).await,
            None => Ok(Default::default()),
        }
    };
    match hints.await {
        Ok(hints) => {
            for tile in tiles {
                if let Some(hint) = hints.get(&tile.id) {
                    tile.artist_preview = *hint;
                }
            }
        }
        Err(error) => tracing::warn!(%error, "artist previews unavailable"),
    }
}

/// The record of a page, or one above it.
pub struct Node {
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    /// Only a series above an anime season or episode has it.
    pub detail: Option<Detail>,
    /// 0 is the record itself, -1 its parent.
    pub depth: i32,
    /// From the record up to this one.
    pub path: Vec<Uuid>,
    pub art: Option<Image>,
    pub musicbrainz: Option<String>,
}

impl Node {
    pub fn cover(&self) -> Option<String> {
        self.art.as_ref().and_then(super::thumbnail).or_else(|| {
            super::sections::archive(&self.kind, "musicbrainz", self.musicbrainz.as_deref()?)
        })
    }
}

/// $1 the record, $2 the release or season that the visitor came from.
const UP: &str = "
WITH RECURSIVE up(id,depth,path) AS (
  SELECT id,0,ARRAY[uuid] FROM items WHERE uuid=$1
  UNION ALL
  SELECT p.id,u.depth-1,u.path||i.uuid
  FROM up u
  CROSS JOIN LATERAL (
    SELECT x.id FROM (
      SELECT show_id AS id FROM seasons WHERE item_id=u.id
      UNION ALL SELECT season_id FROM episodes WHERE item_id=u.id
      UNION ALL SELECT coalesce(r.album_id,(SELECT artist_id FROM artist_credit_names n
          WHERE n.artist_credit_id=r.artist_credit_id ORDER BY n.position LIMIT 1))
        FROM releases r WHERE r.item_id=u.id
      UNION ALL SELECT (SELECT artist_id FROM artist_credit_names n
          WHERE n.artist_credit_id=al.artist_credit_id ORDER BY n.position LIMIT 1)
        FROM albums al WHERE al.item_id=u.id
      UNION ALL (SELECT t.release_id FROM tracks t WHERE t.song_id=u.id
        ORDER BY (t.release_id=(SELECT id FROM items WHERE uuid=$2)) DESC NULLS LAST,
          t.release_id LIMIT 1)
    ) x WHERE x.id IS NOT NULL LIMIT 1
  ) p
  JOIN items i ON i.id=p.id
  WHERE u.depth>-3
)
SELECT id,depth,path FROM up ORDER BY depth";

/// The record and what is above it, the highest first.
pub(super) async fn family(pool: &PgPool, id: Uuid, from: Option<Uuid>) -> Result<Vec<Node>> {
    let up: Vec<(i32, i32, Vec<Uuid>)> = sqlx::query_as(UP)
        .bind(id)
        .bind(from)
        .fetch_all(pool)
        .await?;
    let ids: Vec<i32> = up.iter().map(|u| u.0).collect();
    let sql = format!(
        "SELECT i.id,{API_KIND},i.title,
           CASE WHEN mr.item_id IS NOT NULL THEN i.uuid::text END,
           a.provider,a.type,a.url,a.thumbnail_url
         FROM items i
         LEFT JOIN shows sh ON sh.item_id=i.id
         LEFT JOIN books bk ON bk.item_id=i.id
         LEFT JOIN musicbrainz_records mr ON mr.item_id=i.id
         LEFT JOIN artwork a ON a.id=i.image_id
         WHERE i.id=ANY($1)"
    );
    type Row = (
        i32,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(&ids)
        .fetch_all(pool)
        .await?;
    let mut rows: HashMap<i32, Row> = rows.into_iter().map(|r| (r.0, r)).collect();
    let mut nodes = Vec::new();
    let anime_child = rows.values().any(|r| r.1 == "season" || r.1 == "episode");
    let mut series = None;
    for (item, depth, path) in up {
        let Some((_, mut kind, title, musicbrainz, provider, category, url, thumbnail)) =
            rows.remove(&item)
        else {
            continue;
        };
        if kind == "anime" && depth < 0 && anime_child {
            series = Some((item, nodes.len()));
        }
        let art = provider
            .zip(category)
            .zip(url)
            .map(|((provider, category), url)| {
                Picture {
                    item,
                    provider,
                    r#type: category,
                    url,
                    thumbnail_url: thumbnail,
                    language: None,
                    width: None,
                    height: None,
                    likes: None,
                }
                .image()
            });
        let id = *path.last().unwrap_or(&id);
        // Seasons and episodes of anime are kinds of their own.
        if matches!(kind.as_str(), "season" | "episode") && series.is_some() {
            kind = format!("anime_{kind}");
        }
        nodes.push(Node {
            id,
            kind,
            title,
            detail: None,
            depth,
            path,
            art,
            musicbrainz,
        });
    }
    if let Some((item, at)) = series
        && let Some(found) = catalog::read::records(pool, &[item], "en-US").await?.pop()
    {
        nodes[at].detail = Some(found.record.detail);
    }
    Ok(nodes)
}
