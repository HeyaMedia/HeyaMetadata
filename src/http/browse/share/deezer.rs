//! The song itself at Deezer, by its recording code. The first visitor of a
//! page asks for it, and the answer is kept.
use super::{read, *};
use crate::movies::{self, Admission, SourceKey, clips};
use axum::Json;

#[derive(serde::Serialize)]
pub struct Answer {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

/// The address from the answers that we have.
pub(super) async fn known(
    pool: &PgPool,
    codes: &[String],
    length_ms: Option<i32>,
) -> Result<Option<Url>, ApiError> {
    let sources: Vec<(i32, String)> = sqlx::query_as(
        "SELECT id,key FROM sources
         WHERE provider='deezer' AND section='isrc' AND key=ANY($1) AND state='ready'
         ORDER BY array_position($1,key)",
    )
    .bind(codes)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    if sources.is_empty() {
        return Ok(None);
    }
    let mut conn = pool.acquire().await.map_err(ApiError::unavailable)?;
    for (source, code) in sources {
        let body = crate::sources::body(&mut conn, source)
            .await
            .map_err(ApiError::unavailable)?;
        let track = body
            .and_then(|body| serde_json::from_slice(&body).ok())
            .and_then(|data| clips::track(&code, length_ms, &data));
        if let Some(track) = track {
            return Ok(Url::parse(&format!("https://www.deezer.com/track/{track}")).ok());
        }
    }
    Ok(None)
}

/// Ask for the codes one after the other until one names the song. The page
/// repeats this while the answer is pending.
pub async fn request(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Answer>, ApiError> {
    let song = read::song(&pool, id)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?;
    let answer = |state, url| Ok(Json(Answer { state, url }));
    for code in &song.codes {
        let key = SourceKey::new("deezer", "isrc", code, "und");
        match movies::admit(&pool, crate::movies::Ticket::Internal, &key, None, false)
            .await
            .map_err(ApiError::unavailable)?
        {
            Admission::Fresh => {
                let code = std::slice::from_ref(code);
                if let Some(url) = known(&pool, code, song.length_ms).await? {
                    return answer("ready", Some(url.into()));
                }
            }
            Admission::Missing => {}
            Admission::Pending(_) => return answer("pending", None),
            _ => return answer("paused", None),
        }
    }
    answer("missing", None)
}
