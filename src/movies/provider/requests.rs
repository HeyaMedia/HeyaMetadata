use super::{Outcome, Provider, SourceKey, login};
use crate::catalog::extras;
use reqwest::RequestBuilder;
pub(super) struct Prepared<'a> {
    pub request: RequestBuilder,
    pub login_step: Option<&'a login::Session>,
    pub song: Option<extras::Song>,
}
impl Provider {
    pub(super) fn base(&self, host: &str) -> String {
        if self.fixture {
            self.origin.clone()
        } else {
            format!("https://{host}")
        }
    }
    pub(super) fn fixture_login(&self) -> bool {
        self.fixture && self.enabled.iter().any(|s| s == "fixture_login")
    }
    pub(super) async fn prepare(
        &self,
        pool: &sqlx::PgPool,
        key: &SourceKey,
        continuation: Option<&str>,
        input: Option<&crate::catalog::fingerprint::Input>,
    ) -> Result<Prepared<'_>, Outcome> {
        if !self.fixture
            && matches!(
                key.provider.as_str(),
                "apple" | "deezer" | "lrclib" | "wikidata" | "openopus" | "kitsu" | "anilist"
            )
            && !self.enabled.contains(&key.provider)
        {
            return Err(Outcome::Disabled);
        }
        match key.provider.as_str() {
            "tmdb" | "fanart" | "tvdb" | "tvmaze" | "thexem" | "omdb" => {
                self.screen(key, continuation)
            }
            "anidb" | "mal" | "kitsu" | "anilist" => self.anime(key),
            "wikidata" => Ok(Prepared {
                request: self.client.get(format!(
                    "{}/wiki/Special:EntityData/{}.json",
                    self.base("www.wikidata.org"),
                    key.external
                )),
                login_step: None,
                song: None,
            }),
            _ => self.music(pool, key, continuation, input).await,
        }
    }
}
