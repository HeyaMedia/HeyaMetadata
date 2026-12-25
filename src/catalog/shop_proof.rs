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

/// What an album is known by: its barcode, or its title and number of songs.
#[derive(sqlx::FromRow)]
struct Album {
    id: i32,
    barcode: Option<String>,
    title: String,
    songs: Option<i64>,
}

/// The albums of a set, as another set can be compared with them.
#[derive(Default)]
struct Marks {
    ids: HashSet<i32>,
    codes: HashSet<String>,
    titles: HashSet<(String, i64)>,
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
    }

    fn of(albums: &[Album]) -> Self {
        let mut marks = Self::default();
        for album in albums {
            marks.ids.insert(album.id);
            marks.codes.extend(code(album.barcode.as_deref()));
            if let Some(songs) = album.songs.filter(|n| *n > 0) {
                marks.titles.insert((album.title.clone(), songs));
            }
        }
        marks
    }

    /// The same release by its ID or barcode, or by its title and a number of
    /// songs of at least `least`.
    fn holds(&self, album: &Album, least: i64) -> bool {
        self.ids.contains(&album.id)
            || code(album.barcode.as_deref()).is_some_and(|code| self.codes.contains(&code))
            || album.songs.is_some_and(|songs| {
                songs >= least && self.titles.contains(&(album.title.clone(), songs))
            })
    }
}

/// Whether a shop page is the artist's by its albums, and whether something
/// speaks against it: an album that is a release MusicBrainz credits to the
/// artist, and one that it credits to another of the name. A single song of one
/// title says too little to prove: "Intro" or "Home" is by many of a name.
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
        "SELECT i.id,r.barcode,fold(i.title) AS title,coalesce(s.tracks::bigint,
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

/// The MusicBrainz releases of these artists.
async fn releases(pool: &PgPool, artists: &[i32]) -> sqlx::Result<Vec<Album>> {
    sqlx::query_as(
        "SELECT DISTINCT i.id,r.barcode,fold(i.title) AS title,
           nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0) AS songs
         FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
         JOIN musicbrainz_records m ON m.item_id=r.item_id JOIN items i ON i.id=r.item_id
         WHERE n.artist_id=ANY($1)",
    )
    .bind(artists)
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
    let others = namesakes(pool, &name, artist_id).await?;
    let own = Marks::of(&releases(pool, &[artist_id]).await?);
    let others = Marks::of(&releases(pool, &others).await?);
    for (provider, page) in pages {
        let (proven, against) = judge(&listed(pool, &provider, &page).await?, &own, &others);
        proof.page_proven |= proven;
        proof.page_disputed |= against;
    }
    // Releases that the service made from a shop and that no page is noted for
    // say nothing for the artist, but they can speak against.
    let loose: Vec<Album> = sqlx::query_as(
        "SELECT i.id,r.barcode,fold(i.title) AS title,
           nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0) AS songs
         FROM artist_credit_names n JOIN releases r ON r.artist_credit_id=n.artist_credit_id
         JOIN items i ON i.id=r.item_id
         WHERE n.artist_id=$1
           AND NOT EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=r.item_id)
           AND NOT EXISTS (SELECT FROM shop_albums s WHERE s.release_id=r.item_id)",
    )
    .bind(artist_id)
    .fetch_all(pool)
    .await?;
    proof.page_disputed |= disputed(&loose, &own, &others);
    Ok(Some(proof))
}

/// The MusicBrainz artist that a shop's own artist record is, by the albums of
/// its one page, and how many of them say so. Exactly one artist of the name is
/// proven by them, and no release of the record is one of another.
pub(crate) async fn owner(
    pool: &PgPool,
    record: i32,
    name: &str,
    provider: &str,
    page: &str,
) -> sqlx::Result<Option<(i32, usize)>> {
    let page = listed(pool, provider, page).await?;
    if page.is_empty() {
        return Ok(None);
    }
    let named = namesakes(pool, name, record).await?;
    let mut marks = Vec::with_capacity(named.len());
    for id in named {
        marks.push((id, Marks::of(&releases(pool, &[id]).await?)));
    }
    let mut proven = marks
        .iter()
        .filter(|(_, own)| page.iter().any(|album| own.holds(album, 2)));
    let (Some((only, own)), None) = (proven.next(), proven.next()) else {
        return Ok(None);
    };
    let mut others = Marks::default();
    for (id, marks) in &marks {
        if id != only {
            others.add(marks);
        }
    }
    let credited = credited(pool, record).await?;
    if disputed(&page, own, &others) || disputed(&credited, own, &others) {
        return Ok(None);
    }
    let count = page.iter().filter(|album| own.holds(album, 2)).count();
    Ok(Some((*only, count)))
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
           nullif((SELECT count(*) FROM tracks t WHERE t.release_id=r.item_id),0) AS songs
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
}
