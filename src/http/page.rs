use super::{
    ApiError,
    ui::{self, esc, icon},
};
use crate::stats::Provider;
use axum::{extract::State, response::Html};
use sqlx::PgPool;
use std::fmt::Write;

// The page renders a complete snapshot. With JavaScript it refreshes in place
// from /stats and /stats/activity through the data-stat and data-field hooks.
pub async fn index(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    let s = crate::stats::shared(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let deferred: i64 = s.providers.iter().map(|p| p.deferred).sum();
    let mut out = String::from(
        r#"<div class="status-head"><div><h1>Service status</h1><p class="lead">The shared catalogue, its job queue and every provider, refreshed as it changes.</p></div><span class="live" data-live><i></i><span data-live-text>Database ready</span></span></div><div class="kpis">"#,
    );
    write!(
        out,
        r#"<section class="kpi"><h2>{}Published records</h2><b class="big" data-stat="catalog.total">{}</b><p class="kpi-note">Including seasons, episodes and people.</p><div class="kpi-split">"#,
        icon("catalog"),
        s.catalog.total
    )
    .unwrap();
    for (name, key, n) in [
        ("Movies", "movies", s.catalog.movies),
        ("TV", "tv", s.catalog.tv),
        ("Anime", "anime", s.catalog.anime),
        ("Music", "music", s.catalog.music),
    ] {
        write!(
            out,
            r#"<span><a href="/catalog?group={key}">{name}</a><b data-stat="catalog.{key}">{n}</b></span>"#
        )
        .unwrap();
    }
    // A server without a worker says whether another process is one.
    let worker = crate::lead::worker(&pool).await.unwrap_or("unknown");
    write!(
        out,
        r#"</div></section><section class="kpi"><h2>{}Job queue</h2><div class="kpi-pair"><div><b class="big" data-stat="queue.running">{}</b><small>running</small></div><div><b class="big" data-stat="queue.waiting">{}</b><small>waiting</small></div></div><svg class="spark js-only" viewBox="0 0 120 32" preserveAspectRatio="none" aria-hidden="true"><path class="spark-fill"/><path class="spark-line"/></svg><p class="kpi-note">Deferred <b data-stat="deferred">{deferred}</b> · Discarded <b data-stat="queue.discarded">{}</b></p><p class="kpi-note">worker: {worker}</p></section>"#,
        icon("pulse"),
        s.queue.running,
        s.queue.waiting,
        s.queue.discarded
    )
    .unwrap();
    write!(
        out,
        r#"<section class="kpi"><h2>{}Throughput</h2><b class="big" data-stat="activity.completed_5m">–</b><small>lookups finished in the last 5 minutes</small><p class="kpi-note"><b data-stat="activity.completed_1h">–</b> in the last hour · <b class="bad" data-stat="activity.failed_5m">–</b> failed in 5 minutes</p></section>"#,
        icon("check")
    )
    .unwrap();
    write!(
        out,
        r#"<section class="kpi"><h2>{}Caches</h2><dl class="kpi-list"><div><dt>Movie versions</dt><dd data-stat="movies.cached">{}</dd></div><div><dt>Fresh</dt><dd data-stat="movies.fresh">{}</dd></div><div><dt>Cached misses</dt><dd data-stat="movies.missing">{}</dd></div><div><dt>Failed lookups</dt><dd data-stat="movies.failed">{}</dd></div><div data-image-cache hidden><dt>Images</dt><dd data-stat="image_cache.size">–</dd></div><div data-image-cache hidden><dt>Image hit rate</dt><dd data-stat="image_cache.rate">–</dd></div></dl></section></div>"#,
        icon("picture"),
        s.movies.cached,
        s.movies.fresh,
        s.movies.missing,
        s.movies.failed
    )
    .unwrap();
    write!(
        out,
        r#"<div class="status-grid"><section><div class="title-row"><h2>Providers</h2><span class="total">{}</span><a class="reset" href="/stats">Stats JSON</a></div><div class="queue-grid">"#,
        s.providers.len()
    )
    .unwrap();
    for p in &s.providers {
        out.push_str(&queue_card(p));
    }
    write!(
        out,
        r#"</div></section><section class="activity"><div class="title-row"><h2>Recent activity</h2><a class="reset" href="/stats/activity">Activity JSON</a></div><ol class="feed" data-local><li class="feed-empty">Lookups appear here as the worker runs them.</li></ol></section></div>"#
    )
    .unwrap();
    let asked = crate::limits::asked();
    if !asked.is_empty() {
        let mut clients: Vec<_> = asked.iter().map(|a| a.client).collect();
        clients.sort_unstable();
        clients.dedup();
        write!(
            out,
            r#"<section class="task-list"><div class="title-row"><h2>Media servers</h2><span class="total">{}</span><small>Requests since the service started, at most 24 hours</small></div><div class="queue-grid">"#,
            clients.len()
        )
        .unwrap();
        for client in clients {
            let own = || asked.iter().filter(|a| a.client == client);
            // The page is public, so it shows no name.
            write!(
                out,
                r#"<article class="queue-card"><div class="q-name"><b>{}</b><small>{} in the last full hour</small></div><span class="pill">{}</span><dl class="kpi-list">"#,
                &client.simple().to_string()[..8],
                own().map(|a| a.hour).sum::<u64>(),
                own().map(|a| a.day).sum::<u64>()
            )
            .unwrap();
            for a in own() {
                write!(
                    out,
                    "<div><dt>{}</dt><dd>{}</dd></div>",
                    esc(a.route.trim_start_matches("/v1/")),
                    a.day
                )
                .unwrap();
            }
            out.push_str("</dl></article>");
        }
        out.push_str("</div></section>");
    }
    out.push_str(r#"<section class="task-list"><div class="title-row"><h2>Scheduled work</h2><small>UTC</small></div><div class="queue-grid">"#);
    for task in s.schedules {
        let title = match task.name.as_str() {
            "musicbrainz_sync" => "MusicBrainz updates",
            "musicbrainz_snapshot" => "Snapshot reconciliation",
            "cleanup" => "Maintenance",
            "refresh" => "Catalogue refresh",
            "anidb_titles" => "AniDB titles",
            "thexem_maps" => "TheXEM maps",
            "viewing_orders" => "Viewing orders",
            "anime_collections" => "Anime collections",
            _ => continue,
        };
        write!(out,r#"<article class="queue-card" data-schedule="{}"><div class="q-name"><b>{title}</b><small data-cron>{}</small></div><span class="pill" data-result>{}</span><dl class="q-counts"><div><dt>Last queued</dt><dd data-last>{}</dd></div><div><dt>Next run</dt><dd data-next>{}</dd></div></dl></article>"#,
            esc(&task.name),esc(&task.expression),esc(task.state.as_deref().unwrap_or("No runs")),
            esc(task.last_run.as_deref().unwrap_or("—")),esc(task.next_run.as_deref().unwrap_or("Paused"))).unwrap();
    }
    out.push_str("</div></section>");
    let card = ui::Card::plain(
        "/status",
        "Heya Metadata status",
        "The shared catalogue, its job queue and every provider, refreshed as it changes.",
    );
    Ok(ui::page_with_card(
        "Service status",
        "status",
        "",
        "",
        Some(&card),
        out,
    ))
}

/// The state key and label shown on a provider card. The live script mirrors this.
fn state(p: &Provider) -> (&'static str, String) {
    if p.paused {
        ("paused", "Paused".into())
    } else if p.cooldown_seconds > 0 {
        ("cooldown", format!("Cooldown · {}s", p.cooldown_seconds))
    } else if p.pending > 0 {
        ("active", "Active".into())
    } else {
        ("idle", "Idle".into())
    }
}

fn queue_card(p: &Provider) -> String {
    let (key, label) = state(p);
    let gap = f64::from(p.interval_ms) / 1000.0;
    let mut pace = if p.slots > 1 {
        format!("{} slots · {gap:.1} s apart", p.slots)
    } else {
        format!("1 slot · {gap:.1} s apart")
    };
    if p.provider == "acoustid" {
        pace.push_str(" · needs application and user keys");
    }
    let mut out = format!(
        r#"<article class="queue-card" data-provider="{0}" data-state="{key}">{1}<div class="q-name"><b>{2}</b><small>{pace}</small></div><span class="pill" data-field="state">{label}</span><dl class="q-counts"><div><dt>Pending</dt><dd data-field="pending">{3}</dd></div><div><dt>Deferred</dt><dd data-field="deferred">{4}</dd></div><div><dt>Failed</dt><dd data-field="failed">{5}</dd></div></dl>"#,
        esc(&p.provider),
        ui::mark(&p.provider),
        esc(ui::provider(&p.provider)),
        p.pending,
        p.deferred,
        p.failed
    );
    if let (Some(limit), Some(used)) = (p.quota_limit, p.quota_used) {
        let share = (used * 100 / i64::from(limit.max(1))).clamp(0, 100);
        let period = p.quota_period.as_deref().unwrap_or("period");
        write!(
            out,
            r#"<div class="quota"><svg viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true"><rect width="100" height="4" rx="2"/><rect data-field="quota-bar" width="{share}" height="4" rx="2"/></svg><small data-field="quota-text">{used} of {limit} this {}</small></div>"#,
            esc(period)
        )
        .unwrap();
    }
    out + "</article>"
}
