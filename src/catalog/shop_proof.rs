//! Whether an album can be moved to an artist among several of its name.
//!
//! A shop names the artist of an album only by name, so its artist page can
//! hang on the wrong one, and every album it made is then credited through the
//! page that is in doubt. Only releases that MusicBrainz itself holds say
//! whose a page is.

use std::collections::HashSet;

use anyhow::Result;
use heya_metadata_api::MoveProof;
use sqlx::PgPool;
use uuid::Uuid;

use super::crosswalk::day;

/// What an album is known by: its barcode, or its title with the number of its
/// songs or the day it came out.
#[derive(sqlx::FromRow)]
struct Album {
    id: i32,
    barcode: Option<String>,
    title: String,
    songs: Option<i64>,
    /// As it is written and dated, to show what proved a page.
    name: String,
    date: Option<String>,
}

impl Album {
    /// The day it came out. A title without a letter says nothing with it.
    fn day(&self) -> Option<i64> {
        let named = self.title.chars().any(char::is_alphabetic);
        day(self.date.as_deref()?).filter(|_| named)
    }
}

/// The albums of a set, as another set can be compared with them.
#[derive(Default)]
struct Marks {
    ids: HashSet<i32>,
    codes: HashSet<String>,
    titles: HashSet<(String, i64)>,
    /// Titles with their day, counted from a fixed one.
    days: HashSet<(String, i64)>,
    /// The titles alone, to fetch by.
    named: HashSet<String>,
}

/// A barcode without its leading zeros. Some fields hold a catalogue number.
fn code(barcode: Option<&str>) -> Option<String> {
    let digits = barcode?.trim();
    let whole = digits.len() >= 8 && digits.bytes().all(|b| b.is_ascii_digit());
    let digits = digits.trim_start_matches('0');
    (whole && !digits.is_empty()).then(|| digits.to_owned())
}

impl Marks {
    fn add(&mut self, other: &Marks) {
        self.ids.extend(&other.ids);
        self.codes.extend(other.codes.iter().cloned());
        self.titles.extend(other.titles.iter().cloned());
        self.days.extend(other.days.iter().cloned());
        self.named.extend(other.named.iter().cloned());
    }

    fn of(albums: &[Album]) -> Self {
        let mut marks = Self::default();
        for album in albums {
            marks.ids.insert(album.id);
            marks.codes.extend(code(album.barcode.as_deref()));
            marks.named.insert(album.title.clone());
            if let Some(songs) = album.songs.filter(|n| *n > 0) {
                marks.titles.insert((album.title.clone(), songs));
            }
            if let Some(day) = album.day() {
                marks.days.insert((album.title.clone(), day));
            }
        }
        marks
    }

    /// The same release by its ID or barcode, by its title and its day, or by its
    /// title and a number of songs of at least `least`. Shops count the day in
    /// their own time zone, so it can be the one before or after.
    fn holds(&self, album: &Album, least: i64) -> bool {
        self.ids.contains(&album.id)
            || code(album.barcode.as_deref()).is_some_and(|code| self.codes.contains(&code))
            || album.day().is_some_and(|day| {
                (day - 1..=day + 1).any(|day| self.days.contains(&(album.title.clone(), day)))
            })
            || album.songs.is_some_and(|songs| {
                songs >= least && self.titles.contains(&(album.title.clone(), songs))
            })
    }
}

/// Whether a shop page is the artist's by its albums, and whether something
/// speaks against it: an album that is a release MusicBrainz credits to the
/// artist, and one that it credits to another of the name. A single song of one
/// title says too little to prove: "Intro" or "Home" is by many of a name. Only
/// its day makes it the same one.
fn judge(page: &[Album], own: &Marks, others: &Marks) -> (bool, bool) {
    let proven = page.iter().any(|album| own.holds(album, 2));
    (proven, disputed(page, own, others))
}

fn disputed(albums: &[Album], own: &Marks, others: &Marks) -> bool {
    albums
        .iter()
        .any(|album| others.holds(album, 1) && !own.holds(album, 1))
}

/// The albums of one shop page, as a shop's answers about them say.
async fn listed(pool: &PgPool, provider: &str, page: &str) -> sqlx::Result<Vec<Album>> {
    sqlx::query_as(
        "SELECT i.id,r.barcode,fold(i.title) AS title,i.title AS name,i.date,coalesce(s.tracks::bigint,
             nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0)) AS songs
         FROM shop_albums s JOIN items i ON i.id=s.release_id
         JOIN releases r ON r.item_id=s.release_id
         WHERE s.provider=$1 AND s.page=$2",
    )
    .bind(provider)
    .bind(page)
    .fetch_all(pool)
    .await
}

/// The MusicBrainz releases of these artists that could be one of the albums:
/// by ID, barcode or title. An artist can have tens of thousands, and counting
/// the songs of all of them takes many seconds. The barcode is compared without
/// the space around it and the zeros in front, as `code` writes it; SQL keeps
/// no other rule of `code`, so it fetches no less than `code` accepts.
async fn releases(pool: &PgPool, artists: &[i32], albums: &Marks) -> sqlx::Result<Vec<Album>> {
    let ids: Vec<i32> = albums.ids.iter().copied().collect();
    let codes: Vec<&str> = albums.codes.iter().map(String::as_str).collect();
    let titles: Vec<&str> = albums.named.iter().map(String::as_str).collect();
    sqlx::query_as(
        "WITH found AS MATERIALIZED (
           SELECT DISTINCT i.id,r.barcode,fold(i.title) AS title,i.title AS name,i.date
           FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
           JOIN musicbrainz_records m ON m.item_id=r.item_id JOIN items i ON i.id=r.item_id
           WHERE n.artist_id=ANY($1) AND (i.id=ANY($2)
             OR ltrim(btrim(r.barcode,E' \\t\\n\\r\\f'),'0')=ANY($3) OR fold(i.title)=ANY($4)))
         SELECT f.*,nullif((SELECT count(*) FROM tracks t WHERE t.release_id=f.id),0) AS songs
         FROM found f",
    )
    .bind(artists)
    .bind(ids)
    .bind(codes)
    .bind(titles)
    .fetch_all(pool)
    .await
}

/// Whether the record is MusicBrainz's own and credits the artist, and what its
/// releases say of the artist's shop pages.
pub async fn read(pool: &PgPool, artist: Uuid, record: Uuid) -> Result<Option<MoveProof>> {
    let Some((artist_id, name)): Option<(i32, String)> =
        sqlx::query_as("SELECT id,title FROM items WHERE uuid=$1 AND kind='artist'")
            .bind(artist)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    let credited: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM items i
           JOIN musicbrainz_records m ON m.item_id=i.id
           JOIN LATERAL (SELECT artist_credit_id FROM albums WHERE item_id=i.id
             UNION ALL SELECT artist_credit_id FROM releases WHERE item_id=i.id) r ON true
           JOIN artist_credit_names n ON n.artist_credit_id=r.artist_credit_id
           WHERE i.uuid=$1 AND n.artist_id=$2)",
    )
    .bind(record)
    .bind(artist_id)
    .fetch_one(pool)
    .await?;
    let mut proof = MoveProof {
        artist_id: artist,
        credited,
        page_proven: false,
        page_disputed: false,
    };
    if credited {
        return Ok(Some(proof));
    }
    // The shop pages that list the record. Each is judged on its own, so that a
    // right page does not vouch for a wrong one. A record that no page lists
    // has no proof.
    let pages: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT s.provider,s.page FROM shop_albums s WHERE s.release_id IN (
           SELECT id FROM items WHERE uuid=$1
           UNION ALL
           SELECT r.item_id FROM items a JOIN releases r ON r.album_id=a.id WHERE a.uuid=$1)",
    )
    .bind(record)
    .fetch_all(pool)
    .await?;
    if pages.is_empty() {
        return Ok(Some(proof));
    }
    let mut shown = Vec::with_capacity(pages.len());
    for (provider, page) in pages {
        shown.push(listed(pool, &provider, &page).await?);
    }
    // Releases that the service made from a shop and that no page is noted for
    // say nothing for the artist, but they can speak against.
    let loose: Vec<Album> = sqlx::query_as(
        "SELECT i.id,r.barcode,fold(i.title) AS title,
           nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0) AS songs,
           i.title AS name,i.date
         FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
         JOIN items i ON i.id=r.item_id
         WHERE n.artist_id=$1
           AND NOT EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=r.item_id)
           AND NOT EXISTS (SELECT FROM shop_albums s WHERE s.release_id=r.item_id)",
    )
    .bind(artist_id)
    .fetch_all(pool)
    .await?;
    let mut asked = Marks::of(&loose);
    for page in &shown {
        asked.add(&Marks::of(page));
    }
    let others = namesakes(pool, &name, artist_id).await?;
    let own = Marks::of(&releases(pool, &[artist_id], &asked).await?);
    let others = Marks::of(&releases(pool, &others, &asked).await?);
    for page in &shown {
        let (proven, against) = judge(page, &own, &others);
        proof.page_proven |= proven;
        proof.page_disputed |= against;
    }
    proof.page_disputed |= disputed(&loose, &own, &others);
    Ok(Some(proof))
}

/// Why a shop's own artist record is a MusicBrainz artist.
pub(crate) struct Owner {
    pub(crate) artist: i32,
    /// Albums of the page that say so.
    pub(crate) albums: usize,
    /// MusicBrainz artists of the name that have releases.
    pub(crate) namesakes: i64,
    /// One of those albums: its title at the shop, the release it is, that
    /// release's number of songs and date, and what matched.
    pub(crate) example: [String; 5],
}

/// What of an album of the page says that it is one of these releases.
fn example(page: &[Album], releases: &[Album]) -> Option<[String; 5]> {
    let same_code = |a: &Album, r: &Album| {
        code(a.barcode.as_deref()).is_some_and(|c| code(r.barcode.as_deref()) == Some(c))
    };
    let same_title = |a: &Album, r: &Album| {
        a.songs.is_some_and(|n| n >= 2) && a.songs == r.songs && a.title == r.title
    };
    let same_day = |a: &Album, r: &Album| {
        let days = a.day().zip(r.day());
        a.title == r.title && days.is_some_and(|(a, r)| a.abs_diff(r) <= 1)
    };
    let rules: [(&str, &dyn Fn(&Album, &Album) -> bool); 4] = [
        ("barcode", &same_code),
        ("the release itself", &|a, r| a.id == r.id),
        ("title and number of songs", &same_title),
        ("title and day", &same_day),
    ];
    rules.iter().find_map(|(what, same)| {
        page.iter().find_map(|a| {
            let r = releases.iter().find(|r| same(a, r))?;
            Some([
                a.name.clone(),
                r.name.clone(),
                r.songs.map_or_else(String::new, |n| n.to_string()),
                r.date.clone().unwrap_or_default(),
                (*what).to_owned(),
            ])
        })
    })
}

/// The MusicBrainz artist that a shop's own artist record is, by the albums of
/// its one page. Exactly one artist of the name is proven by them, and no
/// release of the record is one of another.
pub(crate) async fn owner(
    pool: &PgPool,
    record: i32,
    name: &str,
    provider: &str,
    page: &str,
) -> sqlx::Result<Option<Owner>> {
    let page = listed(pool, provider, page).await?;
    if page.is_empty() {
        return Ok(None);
    }
    let credited = credited(pool, record).await?;
    let mut asked = Marks::of(&page);
    asked.add(&Marks::of(&credited));
    let mut found = Vec::new();
    for id in namesakes(pool, name, record).await? {
        let releases = releases(pool, &[id], &asked).await?;
        found.push((id, Marks::of(&releases), releases));
    }
    let mut proven = found
        .iter()
        .filter(|(_, own, _)| page.iter().any(|album| own.holds(album, 2)));
    let (Some((only, own, releases)), None) = (proven.next(), proven.next()) else {
        return Ok(None);
    };
    let mut others = Marks::default();
    for (id, marks, _) in &found {
        if id != only {
            others.add(marks);
        }
    }
    if disputed(&page, own, &others) || disputed(&credited, own, &others) {
        return Ok(None);
    }
    let Some(example) = example(&page, releases) else {
        return Ok(None);
    };
    let namesakes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM unnest($1::int[]) a(id) WHERE EXISTS (
           SELECT FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
           JOIN musicbrainz_records m ON m.item_id=r.item_id WHERE n.artist_id=a.id)",
    )
    .bind(found.iter().map(|(id, ..)| *id).collect::<Vec<_>>())
    .fetch_one(pool)
    .await?;
    Ok(Some(Owner {
        artist: *only,
        albums: page.iter().filter(|album| own.holds(album, 2)).count(),
        namesakes,
        example,
    }))
}

/// The MusicBrainz artists of a name, without one item.
async fn namesakes(pool: &PgPool, name: &str, except: i32) -> sqlx::Result<Vec<i32>> {
    sqlx::query_scalar(
        "SELECT i.id FROM items i WHERE i.kind='artist' AND fold(i.title)=fold($1) AND i.id<>$2
           AND EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)",
    )
    .bind(name)
    .bind(except)
    .fetch_all(pool)
    .await
}

/// The releases that the service made from a shop and that credit this artist.
async fn credited(pool: &PgPool, artist: i32) -> sqlx::Result<Vec<Album>> {
    sqlx::query_as(
        "SELECT i.id,r.barcode,fold(i.title) AS title,
           nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0) AS songs,
           i.title AS name,i.date
         FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
         JOIN items i ON i.id=r.item_id
         WHERE n.artist_id=$1
           AND NOT EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=r.item_id)",
    )
    .bind(artist)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: i32, barcode: &str, title: &str, songs: i64) -> Album {
        Album {
            id,
            barcode: (!barcode.is_empty()).then(|| barcode.into()),
            title: title.into(),
            songs: Some(songs),
            name: title.into(),
            date: None,
        }
    }

    #[test]
    fn only_releases_of_musicbrainz_say_whose_a_page_is() {
        let own = Marks::of(&[album(1, "0886443017559", "first", 8)]);
        let other = Marks::of(&[album(2, "", "sixth", 12)]);
        // The same barcode proves the page, the zeros in front aside.
        let page = [album(10, "886443017559", "renamed", 3)];
        assert_eq!(judge(&page, &own, &other), (true, false));
        // A release of the other artist speaks against it, by ID too.
        let page = [album(2, "", "sixth", 12), album(11, "", "new", 2)];
        assert_eq!(judge(&page, &own, &other), (false, true));
        // A page of albums that nobody else knows proves nothing.
        let page = [album(12, "", "new", 2), album(13, "ABC25D", "other", 1)];
        assert_eq!(judge(&page, &own, &other), (false, false));
        // Title and number of songs together, not the title alone.
        assert_eq!(
            judge(&[album(14, "", "first", 8)], &own, &other),
            (true, false)
        );
        assert_eq!(
            judge(&[album(15, "", "first", 9)], &own, &other),
            (false, false)
        );
    }

    #[test]
    fn one_song_of_the_same_title_proves_nothing() {
        let own = Marks::of(&[album(1, "886443017559", "intro", 1)]);
        let other = Marks::of(&[album(2, "", "home", 1)]);
        let page = [album(20, "", "intro", 1)];
        assert_eq!(judge(&page, &own, &other), (false, false));
        // Its barcode or ID does, and it still speaks against.
        let page = [album(21, "886443017559", "intro", 1)];
        assert_eq!(judge(&page, &own, &other), (true, false));
        assert_eq!(judge(&[album(1, "", "x", 1)], &own, &other), (true, false));
        let page = [album(22, "", "home", 1)];
        assert_eq!(judge(&page, &own, &other), (false, true));
    }

    #[test]
    fn a_song_of_the_same_title_and_day_is_the_same_one() {
        let dated = |id, title: &str, date: &str| Album {
            date: Some(date.into()),
            ..album(id, "", title, 1)
        };
        let own = Marks::of(&[dated(1, "intro", "2020-05-01"), dated(2, "7", "2021-01-01")]);
        let other = Marks::of(&[dated(3, "home", "2020-05-01")]);
        let judged = |title, date| judge(&[dated(20, title, date)], &own, &other);
        assert_eq!(judged("intro", "2020-05-02"), (true, false));
        assert_eq!(judged("intro", "2020-05-03"), (false, false));
        // A year is no day, and a number is no title.
        assert_eq!(judged("intro", "2020"), (false, false));
        assert_eq!(judged("7", "2021-01-01"), (false, false));
        // What another of the name brought out speaks against the page.
        assert_eq!(judged("home", "2020-04-30"), (false, true));
    }
}
