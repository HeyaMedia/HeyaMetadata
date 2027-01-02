use heya_metadata_api::StoppedProvider;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Stats {
    pub service: &'static str,
    pub version: &'static str,
    pub queue: Queue,
    pub schedules: Vec<crate::scheduler::Schedule>,
    pub catalog: Catalog,
    pub providers: Vec<Provider>,
    pub movies: Movies,
    pub provider_paused: bool,
    pub cooldown_seconds: i64,
    /// Present on the local catalogue HTTP server. Counters reset on process restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_cache: Option<ImageCacheStats>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct ImageCacheStats {
    pub files: usize,
    pub bytes: u64,
    pub limit_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub failures: u64,
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Queue {
    pub waiting: i64,
    pub running: i64,
    pub discarded: i64,
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Movies {
    pub cached: i64,
    pub fresh: i64,
    pub missing: i64,
    pub failed: i64,
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Catalog {
    pub movies: i64,
    pub tv: i64,
    pub anime: i64,
    pub music: i64,
    pub total: i64,
}

/// A fixed set of work categories. Provider keys and dynamic sections can
/// contain identifiers and never belong on the public status page.
#[derive(Clone, Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct Due {
    pub kind: String,
    pub count: i64,
    /// Time since the oldest finite due time, excluding future retries.
    pub oldest_seconds: Option<i64>,
    #[serde(default)]
    pub label: String,
}

impl Due {
    fn describe(&mut self) {
        let kind = match self.kind.as_str() {
            "artist_videos" => "Artist videos",
            "track_video" => "Track videos",
            "artist" => "Artists",
            "song" => "Songs",
            "album" => "Albums",
            "movie" => "Movies",
            "show" | "series" => "Series",
            "season" => "Seasons",
            "episode" => "Episodes",
            "book" => "Books",
            "image" => "Images",
            "person" => "People",
            _ => "Other",
        };
        let age = match self.oldest_seconds {
            Some(n) if n >= 86400 => format!("{}d {}h", n / 86400, n / 3600 % 24),
            Some(n) if n >= 3600 => format!("{}h {}m", n / 3600, n / 60 % 60),
            Some(n) if n >= 60 => format!("{}m", n / 60),
            Some(n) => format!("{n}s"),
            None => "unknown".into(),
        };
        self.label = format!("{kind} · {} due · oldest {age}", self.count);
    }
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Provider {
    pub provider: String,
    /// Whether this deployment's lookup worker can call this adapter.
    pub configured: bool,
    pub trial: bool,
    /// Provider turns and completed lookup outcomes since midnight UTC.
    pub starts_today: i64,
    pub matches_today: i64,
    pub misses_today: i64,
    pub failures_today: i64,
    pub last_success: Option<String>,
    #[sqlx(skip)]
    pub status: &'static str,
    #[sqlx(skip)]
    pub status_label: String,
    #[sqlx(skip)]
    pub note: &'static str,
    pub paused: bool,
    /// Why it is not asked now: `key_rejected`, `operator`, `requests_refused`,
    /// `rate_limited`, `provider_quota`, `mapping_unavailable`, `banned`,
    /// `answers_changed`, `fields_empty` or `robot_check`. Null while it is asked.
    pub reason: Option<String>,
    /// When this stop began, in RFC 3339.
    pub since: Option<String>,
    pub cooldown_seconds: i64,
    pub pending: i64,
    /// Due work by type. Excludes running requests and deferred retries.
    #[sqlx(json)]
    pub due: Vec<Due>,
    pub deferred: i64,
    pub failed: i64,
    /// Minimum gap between provider starts across all workers.
    pub interval_ms: i32,
    pub slots: i32,
    /// These are local reservations. Other consumers of a key are invisible.
    pub quota_period: Option<String>,
    pub quota_limit: Option<i32>,
    pub quota_used: Option<i64>,
    pub quota_remaining: Option<i64>,
    pub next_credit_seconds: Option<i64>,
    /// What is not as expected in the daily check of its well-known records.
    pub complaint: Option<String>,
}

impl Provider {
    fn describe(&mut self) {
        for group in &mut self.due {
            group.describe();
        }
        let name = self.provider.as_str();
        let missing = match name {
            "mal" => "Needs a MyAnimeList client ID",
            "trakt" => "Needs a Trakt client ID",
            "apple_music" => "Recommendations require a developer token",
            "genius" => "Needs a Genius token and worker opt-in",
            "youtube" | "audiodb" | "omdb" | "lastfm" | "fanart" | "imvdb" => "Needs an API key",
            "spotify" => "Configure both credentials or neither for oEmbed",
            "tidal" => "Needs a client ID and secret",
            _ => "",
        };
        self.note = match name {
            "github" => "Scheduled anime collections and viewing orders",
            _ if !self.configured => missing,
            "openopus" => "Only for classical works with an Open Opus ID",
            "music_news" => "Artist headlines from two feeds every three hours",
            "wikidata_facts" => "Awards, locations and adaptations from saved Wikidata records",
            "apple" => "Standard Apple catalogue lookup",
            "apple_music" => "Apple Music recommendations",
            "youtube" => "Search budget shared by artist and track lookups",
            "lrclib" => "Lyrics availability and timing only",
            "genius" => "Song availability and links only",
            _ if self.trial => "Trial data is private",
            _ => "",
        };
        let (key, label) = if self.paused {
            ("paused", "Paused".into())
        } else if name == "github" {
            ("scheduled", "Scheduled".into())
        } else if !self.configured && !missing.is_empty() {
            ("unconfigured", "Not configured".into())
        } else if !self.configured {
            ("disabled", "Disabled".into())
        } else if let Some(reason) = self.reason.as_deref() {
            let why = match reason {
                "answers_changed" => "Closed · answers changed".into(),
                "fields_empty" => "Closed · records too empty".into(),
                "robot_check" => "Closed · robot check".into(),
                _ => format!("Cooldown · {}", reason.replace('_', " ")),
            };
            ("cooldown", why)
        } else if self.quota_remaining == Some(0) {
            ("cooldown", "Budget spent".into())
        } else if self.pending > self.deferred {
            ("active", "Active".into())
        } else if self.trial {
            ("trial", "Trial".into())
        } else if self.pending > 0 {
            ("cooldown", "Deferred".into())
        } else {
            ("idle", "Idle".into())
        };
        self.status = key;
        self.status_label = label;
    }
}

/// Whether the provider `p` is not asked now. The gap between two ordinary
/// requests does not count.
const STOP: &str = "SELECT p.paused OR p.next_start_at>now()+interval '5 seconds'
           OR (p.blocked_until>now() AND p.blocked_until<>'infinity') AS now";

/// The providers that are not asked now, for the installations.
pub async fn stopped(pool: &PgPool) -> sqlx::Result<Vec<StoppedProvider>> {
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT p.provider,p.reason,to_char(p.reason_since AT TIME ZONE 'UTC',{RFC3339}),
               CASE WHEN NOT p.paused THEN to_char(greatest(p.next_start_at,
                 nullif(p.blocked_until,'infinity')) AT TIME ZONE 'UTC',{RFC3339}) END
             FROM providers p CROSS JOIN LATERAL ({STOP}) stop
             WHERE stop.now ORDER BY p.provider"
        )))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(provider, reason, since, until)| StoppedProvider {
            provider,
            reason,
            since,
            until,
        })
        .collect())
}

const RFC3339: &str = r#"'YYYY-MM-DD"T"HH24:MI:SS"Z"'"#;

/// The counts of at most some seconds ago. Those who ask at the same time get
/// one measurement, so that open status pages cost the same however many.
pub(crate) async fn shared(pool: &PgPool) -> sqlx::Result<Stats> {
    const AGE: Duration = Duration::from_secs(5);
    static LAST: Mutex<Option<(Instant, Stats)>> = Mutex::const_new(None);
    let mut last = LAST.lock().await;
    if let Some((at, stats)) = last.as_ref()
        && at.elapsed() < AGE
    {
        return Ok(stats.clone());
    }
    let started = Instant::now();
    let stats = read(pool).await?;
    *last = Some((started, stats.clone()));
    Ok(stats)
}

pub async fn read(pool: &PgPool) -> sqlx::Result<Stats> {
    // Small reads that do not depend on each other, asked at the same time.
    let queue = sqlx::query_as::<_, Queue>(
        "SELECT (SELECT count(*) FROM sources WHERE state='waiting') AS waiting,
            (SELECT count(*) FROM sources WHERE state='running') AS running,
            (SELECT count(*) FROM river_job WHERE state='discarded') AS discarded",
    )
    .fetch_one(pool);
    let movies = sqlx::query_as::<_, Movies>(
        "SELECT count(*) FILTER (WHERE changed_at IS NOT NULL) AS cached,
                count(*) FILTER (WHERE state='ready' AND checked_at>now()-interval '24 hours') AS fresh,
                count(*) FILTER (WHERE state='missing' AND checked_at>now()-interval '24 hours') AS missing,
                count(*) FILTER (WHERE state='failed') AS failed
         FROM sources WHERE provider='tmdb' AND section='movie'",
    )
    .fetch_one(pool);
    let tmdb = sqlx::query_as::<_, (bool, i64)>(
        "SELECT paused,greatest(floor(extract(epoch FROM next_start_at-now())),0)::bigint
         FROM providers WHERE provider='tmdb'",
    )
    .fetch_one(pool);
    // The planner's row counts. Counting millions of rows for a status page
    // would cost more than the numbers are worth.
    let catalog = sqlx::query_as::<_, Catalog>(
        "WITH size AS (SELECT c.relname,greatest(c.reltuples,0)::bigint AS n FROM pg_class c
            WHERE c.relnamespace='heya'::regnamespace AND c.relkind='r'),
         shows AS (SELECT count(*) FILTER (WHERE NOT anime) AS tv,
            count(*) FILTER (WHERE anime) AS anime FROM shows),
         sums AS (SELECT
            coalesce(sum(n) FILTER (WHERE relname='movies'),0)::bigint AS movies,
            coalesce(sum(n) FILTER (WHERE relname IN
                ('artists','albums','releases','songs','works')),0)::bigint AS music
            FROM size)
         SELECT movies,tv,anime,music,movies+tv+anime+music AS total FROM sums,shows",
    )
    .fetch_one(pool);
    let providers = sqlx::query_as::<_, Provider>(sqlx::AssertSqlSafe(format!(
        "SELECT p.provider,p.paused,p.interval_ms,p.slots,
           p.blocked_until IS DISTINCT FROM 'infinity'::timestamptz AS configured,
           coalesce(NOT rules.public,false) AS trial,
           coalesce(a.starts,0) AS starts_today,coalesce(a.matches,0) AS matches_today,
           coalesce(a.misses,0) AS misses_today,coalesce(a.failures,0) AS failures_today,
           to_char((SELECT max(h.last_success) FROM provider_activity h WHERE h.provider=p.provider)
                AT TIME ZONE 'UTC',{RFC3339}) AS last_success,
           coalesce(greatest(ceil(extract(epoch FROM greatest(p.next_start_at,
             nullif(p.blocked_until,'infinity'))-now())),0),0)::bigint AS cooldown_seconds,
           CASE WHEN stop.now THEN p.reason END AS reason,
           CASE WHEN stop.now THEN to_char(p.reason_since AT TIME ZONE 'UTC',{RFC3339}) END AS since,
           q.period AS quota_period,q.allowance AS quota_limit,q.used::bigint AS quota_used,
           q.remaining::bigint AS quota_remaining,
           ceil(extract(epoch FROM q.oldest+interval '24 hours'-now()))::bigint AS next_credit_seconds,
           s.pending,s.deferred,s.failed,s.due,
           (SELECT string_agg(name||': '||difference,'; ' ORDER BY name) FROM source_canaries
             WHERE provider=p.provider AND difference IS NOT NULL) AS complaint
         FROM providers p LEFT JOIN ({}) q ON q.provider=p.provider
         LEFT JOIN provider_activity a ON a.provider=p.provider AND a.day=(now() AT TIME ZONE 'UTC')::date
         LEFT JOIN source_rules rules ON rules.provider=p.provider
         CROSS JOIN LATERAL ({STOP}) stop
         CROSS JOIN LATERAL (SELECT
           coalesce(sum(waiting),0)::bigint
             +(SELECT count(*) FROM sources WHERE provider=p.provider AND state='running') AS pending,
           coalesce(sum(later),0)::bigint AS deferred,
           (SELECT count(*) FROM sources WHERE provider=p.provider AND state='failed') AS failed,
           coalesce(jsonb_agg(jsonb_build_object('kind',kind,'count',waiting-later,
                    'oldest_seconds',floor(extract(epoch FROM now()-oldest))::bigint)
                    ORDER BY waiting-later DESC,kind) FILTER(WHERE waiting>later),'[]') AS due
           FROM (
             SELECT CASE WHEN section IN ('album','artist','song','movie','series','episode','season',
                    'artist_videos','track_video','show','book','image','person') THEN section ELSE 'other' END AS kind,
                    count(*) AS waiting,count(*) FILTER(WHERE retry_at>now()) AS later,
                    min(retry_at) FILTER(WHERE retry_at<=now() AND isfinite(retry_at)) AS oldest
             FROM sources WHERE provider=p.provider AND state='waiting' GROUP BY 1
           ) groups
         ) s ORDER BY p.provider",
        crate::budget::USAGE
    )))
    .fetch_all(pool);
    let (queue, movies, (provider_paused, cooldown_seconds), catalog, providers, schedules) = tokio::try_join!(
        queue,
        movies,
        tmdb,
        catalog,
        providers,
        crate::scheduler::schedules(pool)
    )?;
    let mut providers = providers;
    for provider in &mut providers {
        provider.describe();
    }
    Ok(Stats {
        image_cache: None,
        schedules,
        catalog,
        providers,
        movies,
        provider_paused,
        cooldown_seconds,
        service: crate::NAME,
        version: crate::VERSION,
        queue,
    })
}

impl Stats {
    pub fn provider_state(&self) -> String {
        if self.provider_paused {
            "Paused".into()
        } else if self.cooldown_seconds > 0 {
            format!("Cooling down · {}s", self.cooldown_seconds)
        } else {
            "Enabled".into()
        }
    }

    pub fn print(&self) {
        println!(
            "{} catalog records · {} films · {} shows · {} anime · {} music records",
            self.catalog.total,
            self.catalog.movies,
            self.catalog.tv,
            self.catalog.anime,
            self.catalog.music
        );
        for p in &self.providers {
            if let (Some(period), Some(remaining), Some(limit)) =
                (&p.quota_period, p.quota_remaining, p.quota_limit)
            {
                println!(
                    "  {} · {remaining}/{limit} remaining · {period}",
                    p.provider
                );
            }
            if p.paused || p.pending + p.failed + p.cooldown_seconds > 0 {
                println!(
                    "  {} · paused {} · wait {}s · pending {} · deferred {} · failed {}",
                    p.provider, p.paused, p.cooldown_seconds, p.pending, p.deferred, p.failed
                )
            }
        }
        println!(
            "{} · v{}\n\n  Waiting    {:>8}\n  Running    {:>8}\n  Discarded  {:>8}",
            crate::TITLE,
            self.version,
            self.queue.waiting,
            self.queue.running,
            self.queue.discarded
        );
        println!(
            "\n  TMDB       {}\n  Cached     {:>8}\n  Fresh      {:>8}\n  Missing    {:>8}\n  Failed     {:>8}",
            self.provider_state(),
            self.movies.cached,
            self.movies.fresh,
            self.movies.missing,
            self.movies.failed
        );
    }
}
