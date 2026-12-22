use super::{Outcome, Prepared, Provider, SourceKey, login};
impl Provider {
    pub(super) fn screen(
        &self,
        key: &SourceKey,
        continuation: Option<&str>,
    ) -> Result<Prepared<'_>, Outcome> {
        let mut login_step = None;
        let fixture_login = self.fixture_login();
        let request = match key.provider.as_str() {
            "tmdb" if !self.fixture && self.token.is_none() => return Err(Outcome::Disabled),
            "tmdb" if key.external.ends_with("/watch/providers") => {
                let address = crate::catalog::watch::Address::parse(key)
                    .ok_or(Outcome::invalid("stored watch key is malformed"))?;
                let mut req = self
                    .client
                    .get(format!("{}/3/{}", self.origin, address.path()));
                if let Some(token) = &self.token {
                    req = req.bearer_auth(token);
                }
                req
            }
            "tmdb" if key.kind.starts_with("search_") => {
                let Ok(params) =
                    serde_json::from_str::<crate::catalog::candidates::Query>(&key.external)
                else {
                    return Err(Outcome::invalid("search key is malformed"));
                };
                let kind = match &key.kind[7..] {
                    "anime" => "tv",
                    s => s,
                };
                let mut req = if params.imdb {
                    self.client
                        .get(format!("{}/3/find/{}", self.origin, params.query))
                        .query(&[("external_source", "imdb_id")])
                } else {
                    let mut r = self
                        .client
                        .get(format!("{}/3/search/{}", self.origin, kind))
                        .query(&[("query", params.query)]);
                    if let Some(y) = params.year {
                        r = r.query(&[("year", y)]);
                    }
                    r
                }
                .query(&[("language", &key.language)]);
                if let Some(token) = &self.token {
                    req = req.bearer_auth(token);
                }
                req
            }
            "thexem" => {
                let origin = if self.fixture {
                    &self.origin
                } else {
                    "https://thexem.info"
                };
                self.client
                    .get(format!("{origin}/map/all"))
                    .query(&[("origin", "tvdb"), ("id", key.external.as_str())])
            }
            "tvmaze" => {
                let origin = self.base("api.tvmaze.com");
                if let Some(pair) = crate::catalog::tvmaze::lookup(&key.external)
                    && continuation.is_none()
                {
                    self.client
                        .get(format!("{origin}/lookup/shows"))
                        .query(&[pair])
                } else {
                    let id = continuation.unwrap_or(&key.external);
                    if !crate::catalog::lookup::positive(id) {
                        return Err(Outcome::invalid("stored TVmaze ID is malformed"));
                    }
                    self.client.get(format!("{origin}/shows/{id}")).query(&[
                        ("embed[]", "cast"),
                        ("embed[]", "previousepisode"),
                        ("embed[]", "nextepisode"),
                    ])
                }
            }
            "tvdb" => {
                let origin = if self.fixture {
                    &self.origin
                } else {
                    "https://api4.thetvdb.com"
                };
                let page = crate::catalog::translations::address(&key.external);
                let group = match key.kind.as_str() {
                    "tv" | "anime" => "series",
                    "episode" | "anime_episode" => "episodes",
                    "season" | "anime_season" => "seasons",
                    "movie" => "movies",
                    "person" => "people",
                    _ => return Err(Outcome::invalid("kind the provider does not serve")),
                };
                let mut req = match page {
                    Some((series, language, page)) if group == "series" => self
                        .client
                        .get(format!(
                            "{origin}/v4/series/{series}/episodes/default/{language}"
                        ))
                        .query(&[("page", page)]),
                    _ => self
                        .client
                        .get(format!("{origin}/v4/{group}/{}/extended", key.external)),
                };
                if page.is_none() && group == "series" {
                    req = req.query(&[("meta", "episodes")]);
                } else if group == "episodes" {
                    req = req.query(&[("meta", "translations")]);
                }
                if let Some(token) = self.tvdb.clone().or_else(|| self.tvdb_session.bearer()) {
                    req.bearer_auth(token)
                } else if let Some(key) = &self.tvdb_key {
                    login_step = Some(&self.tvdb_session);
                    login::tvdb(&self.client, origin, key)
                } else if fixture_login {
                    login_step = Some(&self.tvdb_session);
                    login::tvdb(&self.client, origin, "fixture")
                } else if self.fixture {
                    req
                } else {
                    return Err(Outcome::Disabled);
                }
            }
            "fanart" => {
                let origin = if self.fixture {
                    &self.origin
                } else {
                    "https://webservice.fanart.tv"
                };
                let group = match key.kind.as_str() {
                    "movie" => "movies",
                    "tv" | "anime" => "tv",
                    "artist" => "music",
                    _ => return Err(Outcome::invalid("kind the provider does not serve")),
                };
                let mut req = self
                    .client
                    .get(format!("{origin}/v3.2/{group}/{}", key.external));
                if let Some(key) = &self.fanart {
                    req = req.query(&[("api_key", key)]);
                } else if !self.fixture {
                    return Err(Outcome::Disabled);
                }
                req
            }
            "tmdb" => {
                let Some((path, append)) = crate::catalog::episodic::tmdb_path(key) else {
                    return Err(Outcome::invalid("kind the provider does not serve"));
                };
                let mut req = self
                    .client
                    .get(format!("{}/3/{path}", self.origin))
                    .query(&[
                        ("language", key.language.as_str()),
                        ("append_to_response", append),
                    ]);
                if let Some(token) = &self.token {
                    req = req.bearer_auth(token);
                }
                req
            }
            "omdb" => {
                let base = if self.fixture {
                    format!("{}/omdb", self.origin)
                } else {
                    "https://www.omdbapi.com/".into()
                };
                let mut req = self.client.get(base).query(&[("i", &key.external)]);
                if let Some(secret) = &self.omdb {
                    req = req.query(&[("apikey", secret)]);
                } else if !self.fixture {
                    return Err(Outcome::Disabled);
                }
                req
            }
            _ => return Err(Outcome::Disabled),
        };
        Ok(Prepared {
            request,
            login_step,
            song: None,
        })
    }
}
