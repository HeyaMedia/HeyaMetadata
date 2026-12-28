//! What the card shows, with a few small queries. A chat waits only some
//! seconds for the first answer, and a whole record of a famous artist with its
//! discography takes longer.
use super::*;
use crate::http::browse::images;
use crate::movies::video::valid_id;

/// So many other albums stand below the card.
const MORE: usize = 4;

/// The form of the picture.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Shape {
    Square,
    Poster,
    Wide,
}

impl Shape {
    pub fn name(self) -> &'static str {
        match self {
            Self::Square => "square",
            Self::Poster => "poster",
            Self::Wide => "wide",
        }
    }
}

pub(super) struct Shared {
    pub id: Uuid,
    pub kind: &'static str,
    pub title: String,
    pub by: String,
    /// Such as the album, the year and the length.
    pub facts: Vec<String>,
    pub cover: Option<String>,
    pub shape: Shape,
    /// What stands behind the card, when it is not the cover.
    pub backdrop: Option<String>,
    /// The story of a film or a series.
    pub about: Option<String>,
    pub offers: Vec<availability::Offer>,
    /// The words of `by`, each with the record that it leads to.
    pub names: Vec<Name>,
    /// The album that the first of the facts names.
    pub album: Option<Uuid>,
    /// Where to listen to it, and whether that is its album.
    pub listen: Vec<(Url, bool)>,
    /// The ID of the video on YouTube, or where to ask for it.
    pub video: Option<String>,
    pub find: Option<String>,
    /// The visitor's country, and those that have offers.
    pub region: String,
    pub markets: Vec<String>,
    /// Where to ask for the song at Deezer, while only its code is known.
    pub ask: Option<String>,
    pub more: Vec<Tile>,
}

/// An album in the row below the card.
#[derive(sqlx::FromRow)]
pub(super) struct Tile {
    pub id: Uuid,
    pub title: String,
    #[sqlx(flatten)]
    art: Art,
}

impl Tile {
    pub fn cover(&self) -> Option<String> {
        self.art.url("release-group")
    }
}

/// The picture of an item, and whether the Cover Art Archive has one for it.
#[derive(sqlx::FromRow, Default)]
struct Art {
    url: Option<String>,
    thumbnail_url: Option<String>,
    archive: Option<Uuid>,
}

/// The columns of `Art` for an item `i`.
macro_rules! art {
    () => {
        "a.url,a.thumbnail_url,CASE WHEN EXISTS(SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)
           AND EXISTS(SELECT FROM releases r WHERE r.has_front AND (r.item_id=i.id OR r.album_id=i.id))
         THEN i.uuid END AS archive"
    };
}

/// The picture of an item `i`, joined as `a`.
macro_rules! picture {
    () => {
        " LEFT JOIN LATERAL (SELECT url,thumbnail_url FROM artwork w WHERE w.item_id=i.id
            AND w.type IN ('front','cover','poster','artistthumb','profile')
            ORDER BY w.id IS NOT DISTINCT FROM i.image_id DESC,w.position,w.id LIMIT 1) a ON true "
    };
}

impl Art {
    fn url(&self, path: &str) -> Option<String> {
        let archive = || {
            let id = self.archive?;
            Some(format!("https://coverartarchive.org/{path}/{id}/front-500"))
        };
        self.url
            .as_deref()
            .and_then(images::preview)
            .or_else(|| images::preview(self.thumbnail_url.as_deref()?))
            .or_else(|| archive().map(cache::display))
    }
}

/// The same recording under other IDs: MusicBrainz has one for each sampler
/// that it is on. They share the title, an artist and nearly the length. A
/// version with a note of its own, such as a concert, only counts with the
/// same ISRC.
macro_rules! same {
    () => {
        "WITH me AS (
  SELECT i.id,i.title,i.disambiguation AS version,i.date,s.artist_credit_id AS credit,nullif(s.length_ms,-1) AS length,s.isrcs,
    (SELECT n.artist_id FROM artist_credit_names n WHERE n.artist_credit_id=s.artist_credit_id
     ORDER BY n.position LIMIT 1) AS artist
  FROM items i JOIN songs s ON s.item_id=i.id WHERE i.uuid=$1
), same AS MATERIALIZED (
  SELECT i.id FROM me JOIN items i ON i.kind='song' AND fold(i.title)=fold(me.title) AND fold(me.title)<>''
  JOIN songs s ON s.item_id=i.id
  WHERE (i.disambiguation IS NULL OR i.disambiguation=me.version OR s.isrcs && me.isrcs)
    AND abs(nullif(s.length_ms,-1)-me.length)<=me.length/10
    AND EXISTS (SELECT FROM artist_credit_names n
      WHERE n.artist_credit_id=s.artist_credit_id AND n.artist_id=me.artist)
  UNION SELECT id FROM me
), on_album AS (
  SELECT DISTINCT coalesce(r.album_id,r.item_id) AS id,r.album_id IS NULL AS is_release,
             coalesce(r.status_id IN (SELECT id FROM terms WHERE name IN ('Bootleg','Withdrawn','Cancelled')),false) AS odd,coalesce(al.artist_credit_id,r.artist_credit_id) AS credit,
    coalesce(cardinality(al.other_type_ids),0)>0 AS other
  FROM same JOIN tracks t ON t.song_id=same.id JOIN releases r ON r.item_id=t.release_id
  LEFT JOIN albums al ON al.item_id=r.album_id
)"
    };
}

#[derive(sqlx::FromRow)]
pub(super) struct Name {
    pub name: String,
    /// What stands between it and the next one.
    pub join: String,
    pub id: Option<Uuid>,
}

/// Each artist of a song, an album or an edition by itself.
async fn names(pool: &PgPool, id: Uuid) -> Result<Vec<Name>, ApiError> {
    sqlx::query_as(
        "SELECT n.name,coalesce(n.join_phrase,'') AS join,a.uuid AS id
         FROM items i
         LEFT JOIN songs s ON s.item_id=i.id
         LEFT JOIN albums al ON al.item_id=i.id
         LEFT JOIN releases r ON r.item_id=i.id
         JOIN artist_credit_names n ON n.artist_credit_id=
           coalesce(s.artist_credit_id,al.artist_credit_id,r.artist_credit_id)
         LEFT JOIN items a ON a.id=n.artist_id
         WHERE i.uuid=$1 ORDER BY n.position",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

#[derive(sqlx::FromRow)]
pub(super) struct Song {
    title: String,
    by: String,
    artist: Option<Uuid>,
    pub length_ms: Option<i32>,
    /// Its recording codes, those of this very recording first.
    pub codes: Vec<String>,
    /// All of its recordings, itself first.
    same: Vec<i32>,
    date: Option<String>,
    album: Option<Uuid>,
    album_title: Option<String>,
    is_release: Option<bool>,
    #[sqlx(flatten)]
    art: Art,
}

/// The song, with the earliest album or single of its own artist before any
/// sampler, and a bootleg last.
pub(super) async fn song(pool: &PgPool, id: Uuid) -> Result<Option<Song>, ApiError> {
    sqlx::query_as(concat!(
        same!(),
        ", best AS (
           SELECT i.id,i.uuid,i.title,i.date,o.is_release,",
        art!(),
        " FROM on_album o JOIN items i ON i.id=o.id",
        picture!(),
        "ORDER BY o.odd,EXISTS(SELECT FROM me JOIN artist_credit_names n ON n.artist_id=me.artist
               WHERE n.artist_credit_id=o.credit) DESC,o.other,
             a.url IS NULL AND NOT EXISTS(SELECT FROM releases r
               WHERE r.has_front AND (r.item_id=i.id OR r.album_id=i.id)),
             i.date NULLS LAST,i.id LIMIT 1)
         SELECT me.title,me.length AS length_ms,coalesce(best.date,me.date) AS date,
           coalesce((SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)
             FROM artist_credit_names n WHERE n.artist_credit_id=me.credit),'') AS by,
           (SELECT uuid FROM items WHERE id=me.artist) AS artist,
           ARRAY(SELECT c.code FROM same JOIN songs s ON s.item_id=same.id,
             unnest(s.isrcs) WITH ORDINALITY AS c(code,at)
             GROUP BY c.code ORDER BY bool_or(same.id=me.id) DESC,min(c.at),c.code LIMIT 3) AS codes,
           ARRAY(SELECT id FROM same ORDER BY id=me.id DESC,id) AS same,
           best.uuid AS album,best.title AS album_title,best.is_release,
           best.url,best.thumbnail_url,best.archive
         FROM me LEFT JOIN best ON true"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)
}

/// The pages of these items at other places, in this order.
async fn pages(pool: &PgPool, kind: &str, items: &[i32]) -> Result<Vec<Url>, ApiError> {
    let (webs, ids): (Vec<String>, Vec<(String, String)>) = tokio::try_join!(
        sqlx::query_scalar(
            "SELECT url FROM websites WHERE item_id=ANY($1) AND NOT ended
             ORDER BY array_position($1,item_id),type,url LIMIT 400",
        )
        .bind(items)
        .fetch_all(pool),
        sqlx::query_as(
            "SELECT provider,value FROM external_ids WHERE item_id=ANY($1)
               AND provider IN ('spotify','apple','deezer','tidal')
             ORDER BY array_position($1,item_id),provider,value LIMIT 100",
        )
        .bind(items)
        .fetch_all(pool),
    )
    .map_err(ApiError::unavailable)?;
    Ok(webs
        .iter()
        .filter_map(|url| outlets::web(url))
        .chain(outlets::from_ids(kind, ids.iter().map(|(a, b)| (a, b))))
        .collect())
}

/// The artist's own releases with one of these recordings, those of the album
/// first.
async fn releases(
    pool: &PgPool,
    songs: &[i32],
    artist: Uuid,
    album: Option<Uuid>,
) -> Result<Vec<i32>, ApiError> {
    sqlx::query_scalar(
        "SELECT r.item_id FROM (SELECT DISTINCT release_id FROM tracks WHERE song_id=ANY($1)) t
         JOIN releases r ON r.item_id=t.release_id
         LEFT JOIN items al ON al.id=r.album_id
         JOIN items i ON i.id=r.item_id
         WHERE EXISTS(SELECT FROM artist_credit_names n JOIN items a ON a.id=n.artist_id
           WHERE n.artist_credit_id=r.artist_credit_id AND a.uuid=$2)
         ORDER BY (al.uuid=$3 OR i.uuid=$3) DESC NULLS LAST,i.date NULLS LAST,i.id LIMIT 60",
    )
    .bind(songs)
    .bind(artist)
    .bind(album)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

/// The video that an earlier search found, or that MusicBrainz names.
async fn video(pool: &PgPool, songs: &[i32], pages: &[Url]) -> Result<Option<String>, ApiError> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT key FROM videos WHERE item_id=ANY($1) AND site='youtube'
         ORDER BY array_position($1,item_id),provider='youtube' DESC,position LIMIT 1",
    )
    .bind(songs)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(found
        .filter(|id| valid_id(id))
        .or_else(|| pages.iter().find_map(|url| video_id(url.as_str()))))
}

/// `whole` also reads what the picture for a chat does not show.
pub(super) async fn gather(
    pool: &PgPool,
    found: &catalog::lookup::Item,
    region: &str,
    whole: bool,
) -> Result<Option<Shared>, ApiError> {
    match found.kind.as_str() {
        "song" => of_song(pool, found.uuid, whole).await,
        "album" | "release" => of_album(pool, found, whole).await,
        "artist" => of_artist(pool, found, whole).await,
        "movie" | "show" | "season" | "episode" => screen::gather(pool, found, region, whole).await,
        _ => Ok(None),
    }
}

pub(super) fn year(date: Option<String>) -> Option<String> {
    date.map(|d| d.chars().take(4).collect())
}

async fn of_song(pool: &PgPool, id: Uuid, whole: bool) -> Result<Option<Shared>, ApiError> {
    let Some(s) = song(pool, id).await? else {
        return Ok(None);
    };
    let path = if s.is_release == Some(true) {
        "release"
    } else {
        "release-group"
    };
    let mut shared = Shared {
        id,
        kind: "song",
        cover: s.art.url(path),
        facts: (s.album_title.into_iter())
            .chain(year(s.date))
            .chain(s.length_ms.map(|ms| duration(ms.into())))
            .collect(),
        title: s.title,
        by: s.by,
        shape: Shape::Square,
        backdrop: None,
        about: None,
        offers: Vec::new(),
        listen: Vec::new(),
        video: None,
        find: None,
        region: String::new(),
        markets: Vec::new(),
        names: Vec::new(),
        album: None,
        ask: None,
        more: Vec::new(),
    };
    if !whole {
        return Ok(Some(shared));
    }
    let artist = s.artist.unwrap_or_default();
    let on_albums = async {
        let releases = releases(pool, &s.same, artist, s.album).await?;
        pages(pool, "release", &releases).await
    };
    let (own, albums, more, names) = tokio::try_join!(
        pages(pool, "recording", &s.same),
        on_albums,
        more(pool, artist, s.album),
        names(pool, id),
    )?;
    (shared.names, shared.album) = (names, s.album);
    shared.video = video(pool, &s.same, &own).await?;
    shared.listen = outlets::services(own)
        .into_iter()
        .filter(|url| video_id(url.as_str()).is_none() || is_music(url))
        .map(|url| (url, false))
        .collect();
    let name = |url: &Url| sites::mark(url).1;
    // The recording code proves the song at Deezer. That goes before its album.
    if !shared.listen.iter().any(|(u, _)| name(u) == Some("Deezer")) && !s.codes.is_empty() {
        match super::deezer::known(pool, &s.codes, s.length_ms).await? {
            Some(url) => shared.listen.push((url, false)),
            None => shared.ask = Some(format!("/share/{id}/deezer")),
        }
    }
    for url in outlets::services(albums) {
        let known = shared.listen.iter().any(|(u, _)| name(u) == name(&url));
        // A list on YouTube is no video, and the video has its own link.
        if !known && name(&url) != Some("YouTube") {
            shared.listen.push((url, true));
        }
    }
    if shared.video.is_none() && s.artist.is_some() {
        shared.find = Some(format!("/catalog/{artist}/youtube/{id}"));
    }
    shared.more = more;
    Ok(Some(shared))
}

fn is_music(url: &Url) -> bool {
    url.host_str() == Some("music.youtube.com")
}

#[derive(sqlx::FromRow)]
struct Album {
    title: String,
    date: Option<String>,
    category: Option<String>,
    by: String,
    artist: Option<Uuid>,
    /// Itself, then the other releases of the same album.
    editions: Vec<i32>,
    #[sqlx(flatten)]
    art: Art,
}

async fn of_album(
    pool: &PgPool,
    found: &catalog::lookup::Item,
    whole: bool,
) -> Result<Option<Shared>, ApiError> {
    let album: Option<Album> = sqlx::query_as(concat!(
        "SELECT i.title,i.date,k.name AS category,",
        art!(),
        ",coalesce((SELECT string_agg(n.name||coalesce(n.join_phrase,''),'' ORDER BY n.position)
             FROM artist_credit_names n WHERE n.artist_credit_id=c.id),'') AS by,
           (SELECT x.uuid FROM artist_credit_names n JOIN items x ON x.id=n.artist_id
             WHERE n.artist_credit_id=c.id ORDER BY n.position LIMIT 1) AS artist,
           ARRAY(SELECT i.id UNION ALL (SELECT e.item_id FROM releases e
             WHERE e.album_id=coalesce(al.item_id,r.album_id) AND e.item_id<>i.id
             ORDER BY e.item_id LIMIT 80)) AS editions
         FROM items i
         LEFT JOIN releases r ON r.item_id=i.id
         LEFT JOIN albums al ON al.item_id=i.id
         LEFT JOIN albums g ON g.item_id=r.album_id
         LEFT JOIN terms k ON k.id=coalesce(al.type_id,g.type_id)
         CROSS JOIN LATERAL (SELECT coalesce(al.artist_credit_id,r.artist_credit_id) AS id) c",
        picture!(),
        "WHERE i.id=$1"
    ))
    .bind(found.id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let Some(a) = album else {
        return Ok(None);
    };
    let path = if found.kind == "release" {
        "release"
    } else {
        "release-group"
    };
    let (mut listen, mut below, mut by) = (Vec::new(), Vec::new(), Vec::new());
    if whole {
        (listen, below, by) = tokio::try_join!(
            pages(pool, "release", &a.editions),
            more(pool, a.artist.unwrap_or_default(), Some(found.uuid)),
            names(pool, found.uuid),
        )?;
    }
    Ok(Some(Shared {
        id: found.uuid,
        kind: "album",
        title: a.title,
        by: a.by,
        facts: a.category.into_iter().chain(year(a.date)).collect(),
        cover: a.art.url(path),
        shape: Shape::Square,
        backdrop: None,
        about: None,
        offers: Vec::new(),
        listen: whole_links(listen),
        video: None,
        find: None,
        region: String::new(),
        markets: Vec::new(),
        names: by,
        album: None,
        ask: None,
        more: below,
    }))
}

fn whole_links(pages: Vec<Url>) -> Vec<(Url, bool)> {
    outlets::services(pages)
        .into_iter()
        .map(|url| (url, false))
        .collect()
}

#[derive(sqlx::FromRow)]
struct Artist {
    title: String,
    area: Option<String>,
    #[sqlx(flatten)]
    art: Art,
}

async fn of_artist(
    pool: &PgPool,
    found: &catalog::lookup::Item,
    whole: bool,
) -> Result<Option<Shared>, ApiError> {
    let artist: Option<Artist> = sqlx::query_as(concat!(
        "SELECT i.title,(SELECT title FROM items WHERE id=x.area_id) AS area,
           a.url,a.thumbnail_url,NULL::uuid AS archive
         FROM items i LEFT JOIN artists x ON x.item_id=i.id",
        picture!(),
        "WHERE i.id=$1"
    ))
    .bind(found.id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let Some(a) = artist else {
        return Ok(None);
    };
    let (mut listen, mut below) = (Vec::new(), Vec::new());
    if whole {
        (listen, below) = tokio::try_join!(
            pages(pool, "artist", std::slice::from_ref(&found.id)),
            more(pool, found.uuid, None),
        )?;
    }
    Ok(Some(Shared {
        id: found.uuid,
        kind: "artist",
        title: a.title,
        by: String::new(),
        facts: a.area.into_iter().collect(),
        cover: a.art.url("artist"),
        shape: Shape::Square,
        backdrop: None,
        about: None,
        offers: Vec::new(),
        listen: whole_links(listen),
        video: None,
        find: None,
        region: String::new(),
        markets: Vec::new(),
        names: Vec::new(),
        album: None,
        ask: None,
        more: below,
    }))
}

/// Other albums by the artist, then singles, the newest first.
async fn more(pool: &PgPool, artist: Uuid, except: Option<Uuid>) -> Result<Vec<Tile>, ApiError> {
    if artist == catalog::music::VARIOUS_ARTISTS {
        return Ok(Vec::new());
    }
    let mut tiles: Vec<Tile> = sqlx::query_as(concat!(
        "WITH newest AS (
           SELECT i.*,array_position(ARRAY['Album','EP','Single'],k.name) AS place
           FROM artist_credit_names n
           JOIN albums al USING(artist_credit_id)
           JOIN items i ON i.id=al.item_id
           JOIN terms k ON k.id=al.type_id AND k.name IN ('Album','EP','Single')
           WHERE n.artist_id=(SELECT id FROM items WHERE uuid=$1)
             AND coalesce(cardinality(al.other_type_ids),0)=0
             AND i.uuid IS DISTINCT FROM $2
             AND NOT EXISTS (SELECT FROM releases r JOIN items o ON o.id=r.item_id
               WHERE r.album_id=al.item_id AND o.uuid=$2)
           ORDER BY place,i.date DESC NULLS LAST,i.id LIMIT $3)
         SELECT i.uuid AS id,i.title,",
        art!(),
        " FROM newest i",
        picture!(),
        "ORDER BY i.place,i.date DESC NULLS LAST,i.id"
    ))
    .bind(artist)
    .bind(except)
    .bind(MORE as i64 * 3)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    // One without a cover would only leave a hole.
    tiles.retain(|t| t.cover().is_some());
    tiles.truncate(MORE);
    Ok(tiles)
}
