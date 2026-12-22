//! Authentication is itself one charged job step. Bearers never enter River,
//! the source table or traces. Cloned workers in one process share cached tokens.
use super::provider::Outcome;
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default, Clone)]
pub struct Session(Arc<Mutex<Option<(Instant, String)>>>);
impl Session {
    pub fn bearer(&self) -> Option<String> {
        self.0
            .lock()
            .ok()?
            .as_ref()
            .filter(|(valid, _)| *valid > Instant::now())
            .map(|(_, t)| t.clone())
    }
    pub fn clear(&self) {
        if let Ok(mut entry) = self.0.lock() {
            *entry = None
        }
    }
    pub fn save(&self, provider: &str, body: &[u8]) -> Outcome {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Outcome::invalid("login answer is not JSON");
        };
        let (token, seconds) = match provider {
            "tvdb" => (&value["data"]["token"], 8 * 3600),
            "tidal" | "spotify" => (
                &value["access_token"],
                value["expires_in"].as_u64().unwrap_or(300).min(86400),
            ),
            _ => return Outcome::invalid("login for an unknown provider"),
        };
        let Some(token) = token
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 16384)
        else {
            return Outcome::Unauthorized;
        };
        let mut entry = match self.0.lock() {
            Ok(entry) => entry,
            Err(_) => return Outcome::invalid("login session lock is poisoned"),
        };
        *entry = Some((
            Instant::now() + Duration::from_secs(seconds.saturating_sub(30).max(1)),
            token.to_owned(),
        ));
        Outcome::Continue(None)
    }
}
pub fn tvdb(client: &Client, origin: &str, key: &str) -> RequestBuilder {
    client
        .post(format!("{origin}/v4/login"))
        .header("Content-Type", "application/json")
        .body(json!({"apikey":key}).to_string())
}
pub fn client_credentials(
    client: &Client,
    endpoint: &str,
    id: &str,
    secret: &str,
) -> RequestBuilder {
    client
        .post(endpoint)
        .basic_auth(id, Some(secret))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("grant_type=client_credentials")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_are_volatile_and_do_not_mix() {
        let tv = Session::default();
        let music = Session::default();
        assert!(matches!(
            tv.save("tvdb", br#"{"data":{"token":"sample"}}"#),
            Outcome::Continue(None)
        ));
        assert_eq!(tv.clone().bearer().as_deref(), Some("sample"));
        assert!(music.bearer().is_none());
        assert!(matches!(
            music.save("tidal", br#"{"error":"invalid_client"}"#),
            Outcome::Unauthorized
        ));
        tv.clear();
        assert!(tv.bearer().is_none());
    }
}
