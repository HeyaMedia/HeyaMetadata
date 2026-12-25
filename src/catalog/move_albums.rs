//! Give store albums to another artist of the same name, from a list that a
//! person has read. Only records that a store made can move: what MusicBrainz
//! says stands. Each album keeps its record, so servers follow it through
//! their own checks, and the file of what stood before puts it back.

use std::{io::Write, path::Path};

use anyhow::{Context, Result, ensure};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The lines of a list: two values each, `#` starts a comment.
fn pairs(path: &Path) -> Result<Vec<(Uuid, String)>> {
    std::fs::read_to_string(path)
        .with_context(|| format!("read {}", path.display()))?
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (release, value) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("not two values: {line}"))?;
            Ok((release.parse()?, value.trim().to_owned()))
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct Album {
    id: i32,
    title: String,
    credit: i32,
    artist_id: i32,
    artist: String,
    artist_uuid: Uuid,
}

/// Whether MusicBrainz holds the item. Its own ID in `external_ids` does not
/// say so: most of its records have no such row.
macro_rules! musicbrainz {
    ($item:literal) => {
        concat!(
            "EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=",
            $item,
            ")"
        )
    };
}

/// The release, when a store made it, with its first credited artist.
async fn album(tx: &mut Transaction<'_, Postgres>, release: Uuid) -> Result<Option<Album>> {
    Ok(sqlx::query_as(concat!(
        "SELECT i.id,i.title,r.artist_credit_id AS credit,a.id AS artist_id,
             a.title AS artist,a.uuid AS artist_uuid
         FROM items i
         JOIN releases r ON r.item_id=i.id
         JOIN artist_credit_names n ON n.artist_credit_id=r.artist_credit_id AND n.position=0
         JOIN items a ON a.id=n.artist_id
         WHERE i.uuid=$1 AND i.kind='release' AND NOT ",
        musicbrainz!("i.id"),
        " FOR UPDATE OF r",
    ))
    .bind(release)
    .fetch_optional(&mut **tx)
    .await?)
}

fn not_a_store_album(release: Uuid) -> String {
    format!("{release} is not a store release with an artist")
}

/// Tell servers about the albums and the artists whose lists changed.
async fn tell(tx: &mut Transaction<'_, Postgres>, mut items: Vec<i32>) -> Result<()> {
    items.sort_unstable();
    items.dedup();
    crate::items::changed_many(tx, &items).await
}

/// Each line of `list` holds a release and the artist that it belongs to.
/// Without `before` nothing is written. With it, what stood is saved there
/// first, in the form that [`put_back`] reads.
pub(crate) async fn move_albums(pool: &PgPool, list: &Path, before: Option<&Path>) -> Result<()> {
    let mut tx = pool.begin().await?;
    // Every line is checked before anything is written, and each that fails
    // is named.
    let (mut moves, mut failed) = (Vec::new(), Vec::new());
    for (release, target) in pairs(list)? {
        let Some(album) = album(&mut tx, release).await? else {
            failed.push(not_a_store_album(release));
            continue;
        };
        let artist: Option<(i32, String)> = match target.parse::<Uuid>() {
            Ok(target) => {
                sqlx::query_as(concat!(
                    "SELECT i.id,i.title FROM items i JOIN artists t ON t.item_id=i.id
                     WHERE i.uuid=$1 AND ",
                    musicbrainz!("i.id")
                ))
                .bind(target)
                .fetch_optional(&mut *tx)
                .await?
            }
            Err(_) => None,
        };
        let Some((artist_id, artist)) = artist else {
            failed.push(format!("{release}: {target} is not a MusicBrainz artist"));
            continue;
        };
        if artist_id == album.artist_id {
            println!("{release} {}: already with {artist}", album.title);
            continue;
        }
        println!(
            "{release} {}: {} {} -> {artist} {target}",
            album.title, album.artist, album.artist_uuid
        );
        moves.push((release, album, artist_id));
    }
    for line in &failed {
        println!("{line}");
    }
    ensure!(
        failed.is_empty(),
        "{} lines fail; nothing was written",
        failed.len()
    );
    let mut file = before
        .map(|path| {
            std::fs::File::create_new(path).with_context(|| format!("create {}", path.display()))
        })
        .transpose()?;
    let (mut touched, moved) = (Vec::new(), moves.len());
    for (release, album, artist_id) in moves {
        let Some(file) = &mut file else {
            continue;
        };
        writeln!(file, "{release} {}", album.credit)?;
        // The printed names stay. Only who the first one is changes.
        let credit: i32 = sqlx::query_scalar(
            "INSERT INTO artist_credits(id)
             VALUES (nextval(pg_get_serial_sequence('artist_credits','id'))) RETURNING id",
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name,join_phrase)
             SELECT $1,CASE WHEN position=0 THEN $3 ELSE artist_id END,position,name,join_phrase
             FROM artist_credit_names WHERE artist_credit_id=$2",
        )
        .bind(credit)
        .bind(album.credit)
        .bind(artist_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE releases SET artist_credit_id=$2 WHERE item_id=$1")
            .bind(album.id)
            .bind(credit)
            .execute(&mut *tx)
            .await?;
        touched.extend([album.id, album.artist_id, artist_id]);
    }
    match file {
        Some(file) => {
            // What stood is on disk before the change is kept.
            file.sync_all()?;
            tell(&mut tx, touched).await?;
            tx.commit().await?;
            println!("{moved} albums moved");
        }
        None => println!("{moved} albums would move; nothing was written"),
    }
    Ok(())
}

/// Give the albums of a before-file the credits they had.
pub(crate) async fn put_back(pool: &PgPool, before: &Path) -> Result<()> {
    let mut tx = pool.begin().await?;
    let (mut touched, mut restored) = (Vec::new(), 0u64);
    for (release, credit) in pairs(before)? {
        let album = album(&mut tx, release)
            .await?
            .with_context(|| not_a_store_album(release))?;
        let credit: i32 = credit.parse()?;
        let former: Option<i32> = sqlx::query_scalar(
            "SELECT artist_id FROM artist_credit_names WHERE artist_credit_id=$1 AND position=0",
        )
        .bind(credit)
        .fetch_optional(&mut *tx)
        .await?;
        ensure!(former.is_some(), "no credit {credit} for {release}");
        sqlx::query("UPDATE releases SET artist_credit_id=$2 WHERE item_id=$1")
            .bind(album.id)
            .bind(credit)
            .execute(&mut *tx)
            .await?;
        touched.extend([album.id, album.artist_id]);
        touched.extend(former);
        restored += 1;
    }
    tell(&mut tx, touched).await?;
    tx.commit().await?;
    println!("{restored} albums put back");
    Ok(())
}
