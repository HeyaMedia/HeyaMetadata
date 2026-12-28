//! Lists of titles for a start page: what is trending, popular and coming, and
//! the best known titles of genres, studios and networks. TMDB ranks films and
//! series, ListenBrainz music. A few hundred requests a day keep all of them.

use super::Provider;
use crate::{
    catalog::viewing_orders::{NotRead, ask},
    movies::worker::{rest, turn},
};
use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{RequestBuilder, header};
use serde::{Deserialize, de::DeserializeOwned};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const STEP: Duration = Duration::from_secs(60);
/// How long a list waits for its provider before the others go on.
const PATIENCE: Duration = Duration::from_secs(20);
/// The most titles of one list.
const SIZE: usize = 100;
/// The titles at the top of a front list that are read before somebody asks.
const AHEAD: i64 = 40;
/// Listed artists and albums from which those with the most listeners are kept.
const LISTED: usize = 300;
/// The most that ListenBrainz counts in one request.
const COUNTED: usize = 1000;
const BODY: usize = 32 * 1024 * 1024;
const PICTURES: &str = "https://image.tmdb.org/t/p";
const VARIOUS_ARTISTS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

/// Studios and networks that people know by name. TMDB does not rank them.
const STUDIOS: [u32; 13] = [
    2, 3, 420, 174, 33, 4, 34, 127928, 521, 9993, 41077, 10342, 1632,
];
const NETWORKS: [u32; 18] = [
    213, 49, 2739, 1024, 2552, 453, 4330, 3353, 2, 6, 16, 19, 71, 174, 67, 4, 80, 56,
];

/// Why a list was not read.
enum Stop {
    /// The provider wants no request now.
    Closed,
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Stop {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

#[derive(Clone)]
enum Source {
    /// A path of TMDB with its parameters, and how many pages of 20.
    Tmdb(String, Vec<(&'static str, String)>, u32),
    Artists,
    Albums,
    /// Albums of the last weeks, or those that are announced.
    Released {
        coming: bool,
    },
}

struct Chart {
    path: String,
    kind: &'static str,
    name: Option<String>,
    /// Where TMDB describes the studio or network.
    about: Option<String>,
    hours: i32,
    source: Source,
}

#[derive(Default)]
struct Row {
    key: String,
    title: String,
    artist: Option<String>,
    date: Option<String>,
    overview: Option<String>,
    poster: Option<String>,
    backdrop: Option<String>,
    rating: Option<f32>,
    votes: Option<i32>,
    genres: Vec<String>,
}

#[derive(Deserialize)]
struct Genre {
    id: u32,
    name: String,
}
#[derive(Deserialize)]
struct Genres {
    genres: Vec<Genre>,
}
#[derive(Deserialize)]
struct Page {
    results: Vec<Title>,
}
#[derive(Deserialize)]
struct Title {
    id: u32,
    #[serde(alias = "name")]
    title: String,
    #[serde(alias = "first_air_date")]
    release_date: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    vote_average: Option<f32>,
    vote_count: Option<i32>,
    #[serde(default)]
    genre_ids: Vec<u32>,
}
#[derive(Deserialize)]
struct Company {
    name: String,
    logo_path: Option<String>,
}
#[derive(Deserialize)]
struct Payload<T> {
    payload: T,
}
#[derive(Deserialize)]
struct Artists {
    artists: Vec<Artist>,
}
#[derive(Deserialize)]
struct Artist {
    artist_mbid: Option<Uuid>,
    artist_name: String,
}
#[derive(Deserialize)]
struct Albums {
    release_groups: Vec<Album>,
}
#[derive(Deserialize)]
struct Album {
    release_group_mbid: Option<Uuid>,
    release_group_name: String,
    artist_name: String,
}
#[derive(Deserialize)]
struct Releases {
    releases: Vec<Release>,
}
#[derive(Deserialize)]
struct Release {
    release_group_mbid: Option<Uuid>,
    release_name: String,
    release_date: String,
    release_group_primary_type: Option<String>,
    release_group_secondary_type: Option<String>,
    artist_credit_name: String,
    #[serde(default)]
    artist_mbids: Vec<Uuid>,
}
#[derive(Deserialize)]
struct Count {
    #[serde(alias = "artist_mbid", alias = "release_group_mbid")]
    id: Uuid,
    total_user_count: Option<i64>,
}

/// The days that the lists of coming titles start and end with.
struct Days {
    /// Two weeks ago.
    before: String,
    today: String,
    tomorrow: String,
    later: String,
}

fn text(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn cover(album: Uuid) -> String {
    format!("https://coverartarchive.org/release-group/{album}/front-500")
}

fn charts(movies: &[Genre], shows: &[Genre], days: &Days) -> Vec<Chart> {
    let front = |path: &str, kind, address: &str, query| Chart {
        path: path.into(),
        kind,
        name: None,
        about: None,
        hours: 6,
        source: Source::Tmdb(address.into(), query, 5),
    };
    let ranked = |mut query: Vec<(&'static str, String)>| {
        query.push(("sort_by", "popularity.desc".into()));
        query
    };
    // News, talk and soap operas run daily and would fill every list.
    let told = ("without_genres", "10763,10767,10766".to_owned());
    let mut all = vec![
        front("movies/trending", "movie", "trending/movie/week", vec![]),
        front("movies/popular", "movie", "movie/popular", vec![]),
        front(
            "movies/upcoming",
            "movie",
            "discover/movie",
            ranked(vec![
                ("primary_release_date.gte", days.tomorrow.clone()),
                ("primary_release_date.lte", days.later.clone()),
            ]),
        ),
        front("shows/trending", "show", "trending/tv/week", vec![]),
        front(
            "shows/popular",
            "show",
            "discover/tv",
            ranked(vec![("vote_count.gte", "100".into()), told.clone()]),
        ),
        front(
            "shows/upcoming",
            "show",
            "discover/tv",
            ranked(vec![
                ("first_air_date.gte", days.tomorrow.clone()),
                ("first_air_date.lte", days.later.clone()),
                told,
            ]),
        ),
    ];
    // TMDB has no genre of anime: these are animation from Japan.
    let anime = |path: &str, kind, query: Vec<(&'static str, String)>| {
        let from = [
            ("with_genres", "16".to_owned()),
            ("with_original_language", "ja".to_owned()),
        ];
        let address = format!("discover/{}", if kind == "movie" { "movie" } else { "tv" });
        front(
            path,
            kind,
            &address,
            from.into_iter().chain(query).collect(),
        )
    };
    all.extend([
        anime(
            "anime/airing",
            "show",
            ranked(vec![
                ("air_date.gte", days.before.clone()),
                ("air_date.lte", days.today.clone()),
            ]),
        ),
        anime(
            "anime/popular",
            "show",
            ranked(vec![("vote_count.gte", "100".into())]),
        ),
        anime(
            "anime/upcoming",
            "show",
            ranked(vec![
                ("first_air_date.gte", days.tomorrow.clone()),
                ("first_air_date.lte", days.later.clone()),
            ]),
        ),
        anime(
            "anime/best",
            "show",
            vec![
                ("vote_count.gte", "300".into()),
                ("sort_by", "vote_average.desc".into()),
            ],
        ),
        anime(
            "anime/movies",
            "movie",
            ranked(vec![("vote_count.gte", "100".into())]),
        ),
    ]);
    for (path, kind, source) in [
        ("albums/new", "album", Source::Released { coming: false }),
        (
            "albums/upcoming",
            "album",
            Source::Released { coming: true },
        ),
        ("albums/popular", "album", Source::Albums),
        ("artists/popular", "artist", Source::Artists),
    ] {
        all.push(Chart {
            path: path.into(),
            kind,
            name: None,
            about: None,
            hours: 24,
            source,
        });
    }
    for (group, kind, address, votes, genres) in [
        ("movies", "movie", "discover/movie", 200, movies),
        ("shows", "show", "discover/tv", 50, shows),
    ] {
        all.extend(genres.iter().map(|genre| Chart {
            path: format!("{group}/genre/{}", genre.id),
            kind,
            name: Some(genre.name.clone()),
            about: None,
            hours: 24,
            source: Source::Tmdb(
                address.into(),
                ranked(vec![
                    ("with_genres", genre.id.to_string()),
                    ("vote_count.gte", votes.to_string()),
                ]),
                3,
            ),
        }));
    }
    for (group, part, kind, address, filter, about, ids) in [
        (
            "movies",
            "studio",
            "movie",
            "discover/movie",
            "with_companies",
            "company",
            &STUDIOS[..],
        ),
        (
            "shows",
            "network",
            "show",
            "discover/tv",
            "with_networks",
            "network",
            &NETWORKS[..],
        ),
    ] {
        all.extend(ids.iter().map(|id| Chart {
            path: format!("{group}/{part}/{id}"),
            kind,
            name: None,
            about: Some(format!("{about}/{id}")),
            hours: 24,
            source: Source::Tmdb(address.into(), ranked(vec![(filter, id.to_string())]), 3),
        }));
    }
    all
}

impl Provider {
    /// Keep the lists up to date until `stop`.
    pub(crate) async fn keep_charts(self, pool: PgPool, stop: CancellationToken) {
        // Tests ask for the lists by name. Others count their requests.
        if self.fixture && !self.enabled.iter().any(|s| s == "charts") {
            return;
        }
        let mut tick = tokio::time::interval(STEP);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = tick.tick() => {}
            }
            tokio::select! {
                () = stop.cancelled() => return,
                result = self.charts(&pool) => if let Err(error) = result {
                    tracing::warn!("could not read the charts: {}", crate::redact::error(&error));
                }
            }
        }
    }

    async fn charts(&self, pool: &PgPool) -> Result<()> {
        // A list that failed is tried again after half an hour.
        let (known, due): (i64, i64) = sqlx::query_as(
            "SELECT count(*),count(*) FILTER (WHERE
                 coalesce(tried_at<now()-interval '30 minutes',true)
                 AND coalesce(fetched_at<now()-interval '6 hours',true)) FROM charts",
        )
        .fetch_one(pool)
        .await?;
        if known > 0 && due == 0 {
            return Ok(());
        }
        let (before, today, tomorrow, later) = sqlx::query_as(
            "SELECT to_char(d-14,'YYYY-MM-DD'),to_char(d,'YYYY-MM-DD'),to_char(d+1,'YYYY-MM-DD'),to_char(d+180,'YYYY-MM-DD')
             FROM (SELECT current_date AS d) t",
        )
        .fetch_one(pool)
        .await?;
        let days = Days {
            before,
            today,
            tomorrow,
            later,
        };
        // Without TMDB there are still the lists of music.
        let genres = async {
            let movies: Genres = self.tmdb(pool, "genre/movie/list", &[]).await?;
            let shows: Genres = self.tmdb(pool, "genre/tv/list", &[]).await?;
            Ok::<_, Stop>((movies.genres, shows.genres))
        };
        let (movies, shows, screen) = match genres.await {
            Ok((movies, shows)) => (movies, shows, true),
            Err(Stop::Closed) => (vec![], vec![], false),
            Err(Stop::Failed(error)) => {
                tracing::warn!(
                    "could not read TMDB's genres: {}",
                    crate::redact::error(&error)
                );
                (vec![], vec![], false)
            }
        };
        let names: HashMap<u32, String> = movies
            .iter()
            .chain(&shows)
            .map(|genre| (genre.id, genre.name.clone()))
            .collect();
        let mut closed = false;
        for (position, chart) in charts(&movies, &shows, &days).iter().enumerate() {
            let from_tmdb = matches!(chart.source, Source::Tmdb(..));
            if from_tmdb && (!screen || closed) {
                continue;
            }
            let due: Option<i32> = sqlx::query_scalar(
                "INSERT INTO charts AS c(path,kind,position,name,tried_at)
                 VALUES($1,$2::item_kind,$3,$4,now())
                 ON CONFLICT(path) DO UPDATE SET tried_at=now(),position=excluded.position,
                     name=coalesce(excluded.name,c.name)
                 WHERE coalesce(c.tried_at<now()-interval '30 minutes',true)
                   AND coalesce(c.fetched_at<now()-make_interval(hours=>$5),true)
                 RETURNING id",
            )
            .bind(&chart.path)
            .bind(chart.kind)
            .bind(position as i32)
            .bind(&chart.name)
            .bind(chart.hours)
            .fetch_optional(pool)
            .await?;
            let Some(id) = due else { continue };
            match self.chart(pool, id, chart, &names, &days).await {
                Ok(()) => {}
                Err(Stop::Closed) => {
                    // Not tried at all: it is due again as soon as it can be.
                    sqlx::query("UPDATE charts SET tried_at=NULL WHERE id=$1")
                        .bind(id)
                        .execute(pool)
                        .await?;
                    closed |= from_tmdb;
                }
                Err(Stop::Failed(error)) => tracing::warn!(
                    chart = chart.path,
                    "could not read a chart: {}",
                    crate::redact::error(&error)
                ),
            }
        }
        Ok(())
    }

    async fn chart(
        &self,
        pool: &PgPool,
        id: i32,
        chart: &Chart,
        genres: &HashMap<u32, String>,
        days: &Days,
    ) -> Result<(), Stop> {
        let (provider, rows) = match &chart.source {
            Source::Tmdb(path, query, pages) => (
                "tmdb",
                self.titles(pool, path, query, *pages, genres).await?,
            ),
            Source::Artists => ("musicbrainz", self.artists(pool).await?),
            Source::Albums => ("musicbrainz", self.albums(pool).await?),
            Source::Released { coming } => {
                ("musicbrainz", self.released(pool, *coming, days).await?)
            }
        };
        // An empty answer is more likely a fault than the truth.
        if rows.is_empty() {
            return Err(anyhow!("the list is empty").into());
        }
        if let Some(about) = &chart.about {
            let company: Company = self.tmdb(pool, about, &[]).await?;
            sqlx::query("UPDATE charts SET name=$2,logo=$3 WHERE id=$1")
                .bind(id)
                .bind(company.name)
                .bind(text(company.logo_path).map(|path| format!("{PICTURES}/w300{path}")))
                .execute(pool)
                .await?;
        }
        store(pool, id, provider, &rows).await?;
        if provider == "tmdb" && chart.hours < 24 {
            self.ahead(pool, id, chart.kind).await?;
        }
        Ok(())
    }

    /// Ask for the titles at the top that have no record yet, behind
    /// everything that somebody waits for.
    async fn ahead(&self, pool: &PgPool, id: i32, kind: &str) -> Result<()> {
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT c.key FROM chart_items c WHERE c.chart_id=$1 AND c.position<=$2
               AND NOT EXISTS(SELECT FROM sources s WHERE s.provider='tmdb' AND s.key=c.key
                   AND s.section=ANY(CASE WHEN $3 THEN ARRAY['movie'] ELSE ARRAY['tv','anime'] END))
             ORDER BY c.position",
        )
        .bind(id)
        .bind(AHEAD)
        .bind(kind == "movie")
        .fetch_all(pool)
        .await?;
        for key in keys {
            ask(
                pool,
                &NotRead {
                    kind: if kind == "movie" { "movie" } else { "tv" },
                    ids: vec![("tmdb", key)],
                    season: None,
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn send<T: DeserializeOwned>(
        &self,
        pool: &PgPool,
        gate: &str,
        request: RequestBuilder,
    ) -> Result<T, Stop> {
        if !turn(pool, gate, PATIENCE).await? {
            return Err(Stop::Closed);
        }
        let response = request.timeout(Duration::from_secs(60)).send().await?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403 | 429 | 503) {
            let (seconds, reason) = match status.as_u16() {
                401 | 403 => (300, "requests_refused"),
                _ => (
                    super::retry_after(response.headers().get(header::RETRY_AFTER)),
                    "rate_limited",
                ),
            };
            rest(pool, gate, seconds, reason, false).await?;
            tracing::warn!(%status, seconds, provider = gate, "no charts now");
            return Err(Stop::Closed);
        }
        if !status.is_success() {
            return Err(anyhow!("{gate} answered {status}").into());
        }
        let body = crate::response_body::read(response, BODY)
            .await
            .map_err(|_| anyhow!("the answer of {gate} broke off or is too long"))?;
        Ok(serde_json::from_slice(&body)
            .with_context(|| format!("{gate} sent another form of answer"))?)
    }

    async fn tmdb<T: DeserializeOwned>(
        &self,
        pool: &PgPool,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, Stop> {
        let mut request = self
            .client
            .get(format!("{}/3/{path}", self.origin))
            .query(&[("language", "en-US"), ("include_adult", "false")])
            .query(query);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        self.send(pool, "tmdb", request).await
    }

    async fn titles(
        &self,
        pool: &PgPool,
        path: &str,
        query: &[(&'static str, String)],
        pages: u32,
        genres: &HashMap<u32, String>,
    ) -> Result<Vec<Row>, Stop> {
        let (mut rows, mut seen) = (Vec::new(), HashSet::new());
        for page in 1..=pages {
            let mut query = query.to_vec();
            query.push(("page", page.to_string()));
            let page: Page = self.tmdb(pool, path, &query).await?;
            let last = page.results.len() < 20;
            // Titles move between the pages while they are read.
            rows.extend(
                page.results
                    .into_iter()
                    .filter(|title| seen.insert(title.id))
                    .map(|title| Row {
                        key: title.id.to_string(),
                        title: title.title,
                        date: text(title.release_date),
                        overview: text(title.overview),
                        poster: text(title.poster_path).map(|p| format!("{PICTURES}/w500{p}")),
                        backdrop: text(title.backdrop_path).map(|p| format!("{PICTURES}/w1280{p}")),
                        rating: title.vote_average.filter(|_| title.vote_count > Some(0)),
                        votes: title.vote_count,
                        genres: title
                            .genre_ids
                            .iter()
                            .filter_map(|id| genres.get(id).cloned())
                            .collect(),
                        ..Row::default()
                    }),
            );
            if last {
                break;
            }
        }
        rows.truncate(SIZE);
        Ok(rows)
    }

    async fn listenbrainz<T: DeserializeOwned>(
        &self,
        pool: &PgPool,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, Stop> {
        let request = self
            .client
            .get(format!("{}/1/{path}", self.base("api.listenbrainz.org")))
            .query(query);
        self.send(pool, "listenbrainz", request).await
    }

    /// How many people ever listened to each of the artists or albums. The lists
    /// count plays, and a few people who repeat one song all day lift it.
    async fn listeners_of(
        &self,
        pool: &PgPool,
        what: &str,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, i64>, Stop> {
        let mut all = HashMap::new();
        for asked in ids.chunks(COUNTED) {
            let field = format!("{}_mbids", what.replace('-', "_"));
            let request = self
                .client
                .post(format!(
                    "{}/1/popularity/{what}",
                    self.base("api.listenbrainz.org")
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&serde_json::json!({ field: asked }))?);
            let counts: Vec<Count> = self.send(pool, "listenbrainz", request).await?;
            all.extend(
                counts
                    .into_iter()
                    .filter_map(|count| Some((count.id, count.total_user_count?))),
            );
        }
        Ok(all)
    }

    async fn artists(&self, pool: &PgPool) -> Result<Vec<Row>, Stop> {
        let query = [("range", "month".to_owned()), ("count", LISTED.to_string())];
        let listed: Payload<Artists> = self
            .listenbrainz(pool, "stats/sitewide/artists", &query)
            .await?;
        let listed: Vec<(Uuid, String)> = listed
            .payload
            .artists
            .into_iter()
            .filter_map(|artist| Some((artist.artist_mbid?, artist.artist_name)))
            .filter(|(id, _)| id.to_string() != VARIOUS_ARTISTS)
            .collect();
        let ids: Vec<_> = listed.iter().map(|(id, _)| *id).collect();
        let listeners = self.listeners_of(pool, "artist", &ids).await?;
        Ok(ranked(listed, |(id, _)| listeners.get(id).copied())
            .into_iter()
            .map(|(id, title)| Row {
                key: id.to_string(),
                title,
                ..Row::default()
            })
            .collect())
    }

    async fn albums(&self, pool: &PgPool) -> Result<Vec<Row>, Stop> {
        let query = [("range", "month".to_owned()), ("count", LISTED.to_string())];
        let listed: Payload<Albums> = self
            .listenbrainz(pool, "stats/sitewide/release-groups", &query)
            .await?;
        let listed: Vec<(Uuid, Album)> = listed
            .payload
            .release_groups
            .into_iter()
            .filter_map(|album| Some((album.release_group_mbid?, album)))
            .collect();
        let ids: Vec<_> = listed.iter().map(|(id, _)| *id).collect();
        let listeners = self.listeners_of(pool, "release-group", &ids).await?;
        Ok(ranked(listed, |(id, _)| listeners.get(id).copied())
            .into_iter()
            .map(|(id, album)| Row {
                key: id.to_string(),
                title: album.release_group_name,
                artist: text(Some(album.artist_name)),
                poster: Some(cover(id)),
                ..Row::default()
            })
            .collect())
    }

    /// Albums around today, by the listeners of their artists: nobody has
    /// listened to most of them yet.
    async fn released(&self, pool: &PgPool, coming: bool, days: &Days) -> Result<Vec<Row>, Stop> {
        let query = [
            ("days", if coming { "90" } else { "30" }.to_owned()),
            ("sort", "release_date".to_owned()),
            ("past", (!coming).to_string()),
            ("future", coming.to_string()),
        ];
        let listed: Payload<Releases> = self
            .listenbrainz(pool, "explore/fresh-releases/", &query)
            .await?;
        let mut seen = HashSet::new();
        let listed: Vec<(Uuid, Uuid, Release)> = listed
            .payload
            .releases
            .into_iter()
            .filter(|release| {
                release.release_group_primary_type.as_deref() == Some("Album")
                    && text(release.release_group_secondary_type.clone()).is_none()
                    && (release.release_date > days.today) == coming
            })
            .filter_map(|release| {
                Some((
                    release.release_group_mbid?,
                    *release.artist_mbids.first()?,
                    release,
                ))
            })
            .filter(|(album, artist, _)| {
                artist.to_string() != VARIOUS_ARTISTS && seen.insert(*album)
            })
            .collect();
        // A new edition of an old album is not a new album.
        let ids: Vec<_> = listed.iter().map(|(album, _, _)| *album).collect();
        let old: HashSet<Uuid> = sqlx::query_scalar(
            "SELECT uuid FROM items WHERE uuid=ANY($1) AND date<to_char(current_date-60,'YYYY-MM-DD')",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        let artists: Vec<Uuid> = listed
            .iter()
            .map(|(_, artist, _)| *artist)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let listeners = self.listeners_of(pool, "artist", &artists).await?;
        let new = listed
            .into_iter()
            .filter(|(album, _, _)| !old.contains(album))
            .collect();
        Ok(ranked(new, |(_, artist, _)| listeners.get(artist).copied())
            .into_iter()
            .map(|(album, _, release)| Row {
                key: album.to_string(),
                title: release.release_name,
                artist: text(Some(release.artist_credit_name)),
                date: Some(release.release_date),
                poster: Some(cover(album)),
                ..Row::default()
            })
            .collect())
    }
}

/// Those with the most listeners. Equal ones keep their order.
fn ranked<T>(mut rows: Vec<T>, listeners: impl Fn(&T) -> Option<i64>) -> Vec<T> {
    rows.sort_by_key(|row| std::cmp::Reverse(listeners(row).unwrap_or(0)));
    rows.truncate(SIZE);
    rows
}

async fn store(pool: &PgPool, id: i32, provider: &str, rows: &[Row]) -> Result<()> {
    ensure!(rows.len() <= SIZE, "the list is too long");
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM chart_items WHERE chart_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let column = |read: fn(&Row) -> Option<String>| rows.iter().map(read).collect::<Vec<_>>();
    sqlx::query(
        "INSERT INTO chart_items(chart_id,position,provider,key,title,artist,date,overview,
             poster,backdrop,rating,votes,genres)
         SELECT $1,n,$2,key,title,artist,date,overview,poster,backdrop,rating,votes,
             CASE WHEN genres='' THEN '{}' ELSE string_to_array(genres,chr(31)) END
         FROM unnest($3::text[],$4::text[],$5::text[],$6::text[],$7::text[],$8::text[],
             $9::text[],$10::real[],$11::integer[],$12::text[])
             WITH ORDINALITY t(key,title,artist,date,overview,poster,backdrop,rating,votes,genres,n)",
    )
    .bind(id)
    .bind(provider)
    .bind(rows.iter().map(|r| &r.key).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| &r.title).collect::<Vec<_>>())
    .bind(column(|r| r.artist.clone()))
    .bind(column(|r| r.date.clone()))
    .bind(column(|r| r.overview.clone()))
    .bind(column(|r| r.poster.clone()))
    .bind(column(|r| r.backdrop.clone()))
    .bind(rows.iter().map(|r| r.rating).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.votes).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|r| r.genres.join("\u{1f}"))
            .collect::<Vec<_>>(),
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE charts SET fetched_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
