use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;

#[derive(Debug, Serialize, JsonSchema)]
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

#[derive(Debug, Serialize, JsonSchema)]
pub struct ImageCacheStats {
    pub files: usize,
    pub bytes: u64,
    pub limit_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub failures: u64,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Queue {
    pub waiting: i64,
    pub running: i64,
    pub discarded: i64,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Movies {
    pub cached: i64,
    pub fresh: i64,
    pub missing: i64,
    pub failed: i64,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Catalog {
    pub movies: i64,
    pub tv: i64,
    pub anime: i64,
    pub music: i64,
    pub total: i64,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Provider {
    pub provider: String,
    pub paused: bool,
    pub cooldown_seconds: i64,
    pub pending: i64,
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
}
pub async fn read(pool: &PgPool) -> sqlx::Result<Stats> {
    let queue = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state IN ('available','scheduled','pending','retryable')) AS waiting,
                count(*) FILTER (WHERE state = 'running') AS running,
                count(*) FILTER (WHERE state = 'discarded') AS discarded
         FROM river_job WHERE state NOT IN ('completed','cancelled')"
    ).fetch_one(pool).await?;
    let movies = sqlx::query_as(
        "SELECT count(document) AS cached,
                count(*) FILTER (WHERE state='ready' AND fresh_until>now()) AS fresh,
                count(*) FILTER (WHERE state='missing' AND fresh_until>now()) AS missing,
                count(*) FILTER (WHERE state='failed') AS failed
         FROM source_record WHERE provider='tmdb' AND kind='movie' AND language<>'und'",
    )
    .fetch_one(pool)
    .await?;
    let (provider_paused,cooldown_seconds)=sqlx::query_as(
        "SELECT paused, greatest(floor(extract(epoch FROM next_start-now())),0)::bigint FROM provider_gate WHERE provider='tmdb'")
        .fetch_one(pool).await?;
    let catalog=sqlx::query_as(
        "SELECT count(*) FILTER(WHERE kind='movie') AS movies,count(*) FILTER(WHERE kind='tv') AS tv,
                count(*) FILTER(WHERE kind='anime') AS anime,
                count(*) FILTER(WHERE kind IN ('artist','release_group','recording','release','work')) AS music,count(*) AS total
         FROM entity e WHERE NOT retired AND EXISTS(SELECT 1 FROM projection p WHERE p.entity_id=e.id)")
         .fetch_one(pool).await?;
    let providers=sqlx::query_as(
        "SELECT g.provider,g.paused,g.interval_ms,g.slots,
           greatest(ceil(extract(epoch FROM g.next_start-now())),0)::bigint AS cooldown_seconds,
           q.period AS quota_period,q.allowance AS quota_limit,q.used AS quota_used,q.remaining AS quota_remaining,
           ceil(extract(epoch FROM q.next_credit-now()))::bigint AS next_credit_seconds,
           s.pending,s.deferred,s.failed
         FROM provider_gate g LEFT JOIN provider_usage q ON q.provider=g.provider
         CROSS JOIN LATERAL (
           SELECT count(*) FILTER(WHERE state IN ('queued','running')) AS pending,
           count(*) FILTER(WHERE deferred AND state='queued') AS deferred,
           count(*) FILTER(WHERE state='failed') AS failed
           FROM source_record WHERE provider=g.provider AND state IN ('queued','failed','running')
         ) s ORDER BY g.provider").fetch_all(pool).await?;
    Ok(Stats {
        image_cache: None,
        schedules: crate::scheduler::schedules(pool).await?,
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
