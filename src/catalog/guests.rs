//! Which artist of a name is a guest of another one.
use anyhow::Result;
use heya_metadata_api::ArtistGuests;
use sqlx::PgPool;
use uuid::Uuid;

/// The artists of exactly this name that MusicBrainz credits together with
/// `artist` on a recording or a release. None when we do not know the artist.
pub async fn read(pool: &PgPool, artist: Uuid, name: &str) -> Result<Option<ArtistGuests>> {
    let Some(id): Option<i32> =
        sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1 AND kind='artist'")
            .bind(artist)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    // A name of punctuation alone has no folded form, and all of those are equal.
    let guests: Vec<Uuid> = sqlx::query_scalar(
        "SELECT x.uuid FROM items x
         WHERE x.kind='artist' AND fold(x.title)=fold($2) AND x.id<>$1
           AND (fold($2)<>'' OR lower(x.title)=lower($2))
           AND EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=x.id)
           AND EXISTS (
               SELECT FROM artist_credit_names n
               JOIN artist_credit_names w
                 ON w.artist_credit_id=n.artist_credit_id AND w.artist_id=$1
               WHERE n.artist_id=x.id AND (
                 EXISTS (SELECT FROM songs s JOIN musicbrainz_records m ON m.item_id=s.item_id
                         WHERE s.artist_credit_id=n.artist_credit_id)
                 OR EXISTS (SELECT FROM releases r JOIN musicbrainz_records m ON m.item_id=r.item_id
                         WHERE r.artist_credit_id=n.artist_credit_id)))
         ORDER BY x.uuid LIMIT 20",
    )
    .bind(id)
    .bind(name.trim())
    .fetch_all(pool)
    .await?;
    Ok(Some(ArtistGuests {
        artist_id: artist,
        guests,
    }))
}
