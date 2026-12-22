use super::{Outcome, Prepared, Provider, SourceKey};
impl Provider {
    pub(super) fn anime(&self, key: &SourceKey) -> Result<Prepared<'_>, Outcome> {
        let request = {
            let Some((_, _, external)) = crate::catalog::anime_sources::address(key) else {
                return Err(Outcome::invalid("stored anime key is malformed"));
            };
            match key.provider.as_str() {
                "anidb" => {
                    let Some(name) = self
                        .anidb_client
                        .as_deref()
                        .or(self.fixture.then_some("fixture"))
                    else {
                        return Err(Outcome::Disabled);
                    };
                    let origin = if self.fixture {
                        &self.origin
                    } else {
                        "http://api.anidb.net:9001"
                    };
                    self.client
                        .get(format!("{origin}/httpapi"))
                        .header(reqwest::header::USER_AGENT, crate::movies::ANIDB_USER_AGENT)
                        .header("Accept", "application/xml, text/xml")
                        .query(&[
                            ("request", "anime"),
                            ("client", name),
                            ("clientver", "1"),
                            ("protover", "1"),
                            ("aid", external),
                        ])
                }
                "mal" => {
                    let mut req = self
                        .client
                        .get(format!(
                            "{}/v2/anime/{external}",
                            self.base("api.myanimelist.net")
                        ))
                        .query(&[(
                            "fields",
                            "title,main_picture,alternative_titles,start_date,media_type,recommendations",
                        )]);
                    if let Some(client) = &self.mal_client {
                        req = req.header("X-MAL-CLIENT-ID", client)
                    } else if !self.fixture {
                        return Err(Outcome::Disabled);
                    }
                    req
                }
                "anilist" => {
                    let query = "query ($id:Int!) { Media(id:$id, type:ANIME) { id type format title { romaji english native } coverImage { medium large extraLarge } recommendations(perPage:25,sort:RATING_DESC) { nodes { rating mediaRecommendation { id type title { english romaji } coverImage { large } } } } } }";
                    let body = serde_json::json!({"query":query,"variables":{"id":external.parse::<i64>().ok()}});
                    self.client
                        .post(self.base("graphql.anilist.co"))
                        .header("Content-Type", "application/json")
                        .body(body.to_string())
                }
                _ => self.client.get(format!(
                    "{}/api/edge/anime/{external}",
                    self.base("kitsu.app")
                )),
            }
        };
        Ok(Prepared {
            request,
            login_step: None,
            song: None,
        })
    }
}
