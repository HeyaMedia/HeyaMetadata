//! TheXEM's list of the shows that it has a map for. One request a day tells
//! which shows are worth a question of their own.
use crate::response_body;
use anyhow::{Result, ensure};
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration;

const LIST: &str = "https://thexem.info/map/havemap?origin=tvdb";
const LARGEST: usize = 4 << 20;

#[derive(Deserialize)]
struct Answer {
    result: String,
    data: Vec<Id>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Id {
    Text(String),
    Number(u64),
}

fn shows(body: &[u8]) -> Result<Vec<String>> {
    let answer: Answer = serde_json::from_slice(body)?;
    ensure!(answer.result == "success", "TheXEM gave no list");
    let shows: Vec<String> = answer
        .data
        .into_iter()
        .map(|id| match id {
            Id::Text(id) => id,
            Id::Number(id) => id.to_string(),
        })
        .filter(|id| super::super::lookup::positive(id))
        .collect();
    ensure!(!shows.is_empty(), "TheXEM's list is empty");
    Ok(shows)
}

/// Ask for the map of each show that had none before, and once a week for those
/// that are known, as maps change.
pub(crate) async fn sync(pool: &PgPool) -> Result<i64> {
    let paused: Option<bool> = sqlx::query_scalar(
        "SELECT paused OR coalesce(blocked_until>now(),false) FROM providers
         WHERE provider='thexem'",
    )
    .fetch_optional(pool)
    .await?;
    if paused != Some(false) {
        return Ok(0);
    }
    let response = crate::loopback::guard(reqwest::Client::builder())
        .user_agent(concat!("HeyaMetadata/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(60))
        .build()?
        .get(LIST)
        .send()
        .await?
        .error_for_status()?;
    let body = response_body::read(response, LARGEST)
        .await
        .map_err(|error| match error {
            response_body::Error::TooLarge => anyhow::anyhow!("TheXEM's list is too large"),
            response_body::Error::Read(error) => error.into(),
        })?;
    let asked = sqlx::query(
        "UPDATE sources s SET state='waiting',attempts=0,error=NULL,retry_at=now(),
             changed_at=coalesce(s.changed_at,s.checked_at)
         FROM unnest($1::text[]) known(id)
         WHERE s.provider='thexem' AND s.key=known.id
           AND (s.state='missing' OR s.state='ready' AND s.checked_at<now()-interval '7 days')",
    )
    .bind(shows(&body)?)
    .execute(pool)
    .await?;
    Ok(i64::try_from(asked.rows_affected())?)
}

#[cfg(test)]
mod tests {
    use super::shows;

    #[test]
    fn a_list_without_shows_is_no_answer() {
        let list = br#"{"result":"success","data":["70668",70900,"x"],"message":""}"#;
        assert_eq!(shows(list).unwrap(), ["70668", "70900"]);
        assert!(shows(br#"{"result":"success","data":[],"message":""}"#).is_err());
        assert!(shows(br#"{"result":"failure","data":["1"],"message":""}"#).is_err());
    }
}
