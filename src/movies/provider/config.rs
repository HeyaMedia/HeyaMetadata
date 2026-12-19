use super::{Provider, login};
use anyhow::{Result, ensure};
use reqwest::{Client, Url};
use std::{env, time::Duration};
impl Provider {
    pub fn from_env() -> Result<Self> {
        let token = env::var("HEYA_METADATA_TMDB_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let omdb = env::var("HEYA_METADATA_OMDB_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let fanart = env::var("HEYA_METADATA_FANART_KEY")
            .ok()
            .filter(|v| !v.is_empty());
        let tvdb = env::var("HEYA_METADATA_TVDB_TOKEN")
            .ok()
            .filter(|v| !v.is_empty());
        let opt = |name: &str| env::var(name).ok().filter(|v| !v.trim().is_empty());
        let tvdb_key = opt("HEYA_METADATA_TVDB_API_KEY");
        let spotify_id = opt("HEYA_METADATA_SPOTIFY_CLIENT_ID");
        let spotify_secret = opt("HEYA_METADATA_SPOTIFY_CLIENT_SECRET");
        let tidal_id = opt("HEYA_METADATA_TIDAL_CLIENT_ID");
        let tidal_secret = opt("HEYA_METADATA_TIDAL_CLIENT_SECRET");
        let mal_client = opt("HEYA_METADATA_MAL_CLIENT_ID");
        let anidb_client = opt("HEYA_METADATA_ANIDB_CLIENT");
        if let Some(name) = &anidb_client {
            ensure!(
                (4..=16).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_lowercase()),
                "invalid AniDB client identifier"
            );
        }
        let acoustid = opt("HEYA_METADATA_ACOUSTID_APP_KEY");
        let acoustid_user = opt("HEYA_METADATA_ACOUSTID_USER_KEY");
        let discogs = opt("HEYA_METADATA_DISCOGS_TOKEN");
        let lastfm = opt("HEYA_METADATA_LASTFM_KEY");
        let youtube = opt("HEYA_METADATA_YOUTUBE_API_KEY");
        let enabled = opt("HEYA_METADATA_ENABLED")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .collect();
        let fixture = env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some();
        let origin = if let Ok(value) = env::var("HEYA_METADATA_FIXTURE_ORIGIN") {
            let url = Url::parse(&value)?;
            ensure!(
                token.is_none()
                    && omdb.is_none()
                    && tvdb.is_none()
                    && tvdb_key.is_none()
                    && spotify_id.is_none()
                    && spotify_secret.is_none()
                    && tidal_id.is_none()
                    && tidal_secret.is_none()
                    && mal_client.is_none()
                    && anidb_client.is_none()
                    && acoustid.is_none()
                    && acoustid_user.is_none()
                    && discogs.is_none()
                    && lastfm.is_none()
                    && youtube.is_none()
                    && fanart.is_none()
                    && url.scheme() == "http"
                    && url.host_str() == Some("127.0.0.1")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "fixtures require a loopback HTTP origin and no provider credentials"
            );
            url.origin().ascii_serialization()
        } else {
            "https://api.themoviedb.org".to_owned()
        };
        let client = Client::builder()
            .no_proxy()
            .user_agent(concat!(
                "HeyaMetadata/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/HeyaMedia/HeyaMetadata)"
            ))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        Ok(Self {
            client,
            origin,
            token,
            omdb,
            fixture,
            fanart,
            tvdb,
            tvdb_key,
            spotify_id,
            spotify_secret,
            spotify_session: login::Session::default(),
            tidal_id,
            tidal_secret,
            anidb_client,
            mal_client,
            tvdb_session: login::Session::default(),
            tidal_session: login::Session::default(),
            discogs,
            lastfm,
            youtube,
            enabled,
            acoustid,
            acoustid_user,
        })
    }
}
