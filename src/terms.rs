//! The small lists that columns named `*_id` point to: languages, countries,
//! jobs, statuses and the like.

use std::{
    collections::HashMap,
    sync::{LazyLock, RwLock},
};

use anyhow::Result;
use sqlx::PgConnection;

static KNOWN: LazyLock<RwLock<HashMap<(String, String), i16>>> = LazyLock::new(Default::default);

/// The term of a family with this code, added when it is new. A MusicBrainz
/// term has its ID as the code, so it is also found by its name.
pub(crate) async fn id(
    conn: &mut PgConnection,
    family: &str,
    code: &str,
    name: &str,
) -> Result<i16> {
    let key = (family.to_owned(), code.to_owned());
    if let Some(id) = KNOWN.read().expect("term cache").get(&key) {
        return Ok(*id);
    }
    // A term added by this transaction can still be rolled back, so it is not
    // remembered.
    let found: Option<(i16, bool)> = sqlx::query_as(
        "SELECT id,coalesce(xmin::text::bigint<>pg_current_xact_id_if_assigned()::text::bigint
                % 4294967296,true)
         FROM terms WHERE family=$1 AND (code=$2 OR name=$3 AND musicbrainz_id IS NOT NULL)
         ORDER BY code=$2 DESC,id LIMIT 1",
    )
    .bind(family)
    .bind(code)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, committed)) = found {
        if committed {
            KNOWN.write().expect("term cache").insert(key, id);
        }
        return Ok(id);
    }
    Ok(sqlx::query_scalar(
        "INSERT INTO terms(family,code,name) VALUES($1,$2,$3)
         ON CONFLICT (family,code) DO UPDATE SET code=excluded.code RETURNING id",
    )
    .bind(family)
    .bind(code)
    .bind(name)
    .fetch_one(conn)
    .await?)
}
