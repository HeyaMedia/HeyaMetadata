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
        let discogs = opt("HEYA_METADATA_DISCOGS_TOKEN");
        let lastfm = opt("HEYA_METADATA_LASTFM_KEY");
        let youtube = opt("HEYA_METADATA_YOUTUBE_API_KEY");
        let enabled = opt("HEYA_METADATA_ENABLED")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .collect();
        let only = only();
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
                    && discogs.is_none()
                    && lastfm.is_none()
                    && youtube.is_none()
                    && opt("HEYA_METADATA_IMVDB_KEY").is_none_or(|s| s == "made-up")
                    && crate::catalog::more::audiodb::own_key().is_none_or(|s| s == "made-up")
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
        let client = crate::loopback::guard(Client::builder().no_proxy())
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
            lists: Default::default(),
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
            only,
        })
    }
}

/// Providers on trial. A worker leaves their rows alone, and does not close
/// them either, until `HEYA_METADATA_ENABLED` or `HEYA_METADATA_ONLY` names them.
const TRIAL: [&str; 8] = [
    "imvdb",
    "bandcamp",
    "beatport",
    "genius",
    "musicmap",
    "qobuz",
    "setlistfm",
    "ticketmaster",
];

/// The providers of `HEYA_METADATA_ONLY`. A worker with it works beside the
/// one that has the queue, and touches nothing but these.
pub(crate) fn only() -> Vec<String> {
    env::var("HEYA_METADATA_ONLY")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Provider {
    /// The providers whose rows belong to this worker, and whether it can ask them.
    pub(crate) fn served(&self) -> Vec<(&'static str, bool)> {
        let enabled = |name: &str| self.enabled.iter().any(|s| s == name);
        let only = |name: &str| self.only.iter().any(|s| s == name);
        let configured = |name| env::var(name).is_ok_and(|s| !s.trim().is_empty());
        let mut all = vec![
            ("tmdb", self.token.is_some()),
            ("tvdb", self.tvdb_key.is_some() || self.tvdb.is_some()),
            ("fanart", self.fanart.is_some()),
            ("omdb", self.omdb.is_some()),
            ("anidb", self.anidb_client.is_some()),
            ("mal", self.mal_client.is_some()),
            ("discogs", self.discogs.is_some()),
            ("lastfm", self.lastfm.is_some()),
            ("youtube", self.youtube.is_some()),
            (
                "spotify",
                self.spotify_id.is_some() == self.spotify_secret.is_some(),
            ),
            (
                "tidal",
                self.tidal_id.is_some() && self.tidal_secret.is_some(),
            ),
            ("apple_music", configured("HEYA_METADATA_APPLE_MUSIC_TOKEN")),
            ("trakt", configured("HEYA_METADATA_TRAKT_CLIENT_ID")),
            ("musicbrainz", true),
            ("coverart", true),
            ("listenbrainz", true),
            ("lrclib", true),
            ("thexem", true),
            ("tvmaze", true),
            ("wikipedia", true),
            (
                "anime_lists",
                self.anidb_client.is_some()
                    || self.mal_client.is_some()
                    || enabled("anilist")
                    || enabled("kitsu"),
            ),
            ("apple", enabled("apple")),
            ("deezer", enabled("deezer")),
            ("wikidata", enabled("wikidata")),
            ("openopus", enabled("openopus")),
            ("kitsu", enabled("kitsu")),
            ("anilist", enabled("anilist")),
        ];
        if self.fixture {
            for (name, available) in &mut all {
                *available = enabled(name);
            }
        }
        all.extend(TRIAL.map(|name| {
            let reader = crate::catalog::more::reader(name);
            (name, reader.is_some_and(|r| r.secret().is_some()))
        }));
        all.push(("audiodb", true));
        all.push(("music_news", true));
        all.push(("wikidata_facts", true));
        // Without a paid key this worker has no say about TheAudioDB. Closing it
        // here would close it for a worker that is started to try it.
        let paid = !self.fixture && crate::catalog::more::audiodb::own_key().is_some();
        all.retain(|(name, _)| {
            let on = match *name {
                "audiodb" => paid,
                // Read without anybody asking, which a test would have to expect.
                "music_news" | "wikidata_facts" => !self.fixture,
                name => !TRIAL.contains(&name),
            };
            (self.only.is_empty() || only(name)) && (on || enabled(name) || only(name))
        });
        all
    }

    /// All replicas of one worker deployment share the same credentials.
    /// The API and scheduler only need the list of usable providers.
    pub(crate) async fn register(&self, pool: &sqlx::PgPool) -> Result<()> {
        let served = self.served();
        for name in &self.only {
            ensure!(
                served.iter().any(|(known, _)| known == name),
                "HEYA_METADATA_ONLY names {name}, which is no provider"
            );
        }
        let all: Vec<&str> = served.iter().map(|(name, _)| *name).collect();
        let providers: Vec<&str> = served
            .iter()
            .filter(|(_, available)| *available)
            .map(|(name, _)| *name)
            .collect();
        crate::catalog::more::register(pool, &all).await?;
        // A provider that no worker can ask must not leave a page pending. One
        // without a row would count as usable.
        sqlx::query(
            "INSERT INTO providers(provider,interval_ms,slots) SELECT name,1100,1
             FROM unnest($1::text[]) name
             WHERE NOT EXISTS(SELECT FROM providers p WHERE p.provider=name)
             ON CONFLICT DO NOTHING",
        )
        .bind(&all)
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE providers SET blocked_until=
                CASE WHEN provider=ANY($1) THEN NULL ELSE 'infinity'::timestamptz END
             WHERE provider=ANY($2) AND ((provider=ANY($1) AND blocked_until='infinity')
                OR (NOT provider=ANY($1) AND blocked_until IS DISTINCT FROM 'infinity'))",
        )
        .bind(&providers)
        .bind(&all)
        .execute(pool)
        .await?;
        Ok(())
    }
}
