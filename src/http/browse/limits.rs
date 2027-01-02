//! Allowances for the actions that start provider work. Each visitor has a
//! small allowance per minute, and the whole site has a ceiling, because a
//! forwarded address can be forged when a request skips the proxy. Provider
//! budgets and queue limits still apply behind both.
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
/// Forget the oldest windows rather than grow without bound.
const VISITORS: usize = 20_000;

/// Documents that one address without a token may have made in a minute, and a
/// quarter of what all of them may. Hundreds of media servers can share one.
static DOCUMENTS: LazyLock<u32> = LazyLock::new(|| {
    std::env::var("HEYA_METADATA_STRANGER_DOCUMENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3_000)
});

/// What one visitor may do in a window, then everyone together.
fn allowance(action: &str) -> (u32, u32) {
    match action {
        "youtube" | "preview" => (60, 1200),
        "queue" => (12, 240),
        // What a view of a published record still lacks.
        "parts" => (12, 240),
        "document" => (*DOCUMENTS, DOCUMENTS.saturating_mul(4)),
        // A miss asks up to three sources.
        "search" => (10, 60),
        // The public MusicBrainz API: one request a second as at the original,
        // twice that for what one ID names, and all of it may come at once.
        "musicbrainz" => (120, 2400),
        "musicbrainz search" => (60, 600),
        // Pages for one crawler, by its name: two a second. Then for all of them.
        "crawl" => (120, 600),
        // Searches of a store for editions, and the albums read from them. A
        // server with a new library asks for thousands, and nobody waits.
        "stores" => (5_000, 12_000),
        // A media server's own address and port.
        "reach" => (5, 120),
        _ => (30, 600),
    }
}

/// How long an allowance lasts.
fn window(action: &str) -> Duration {
    match action {
        "stores" => 60 * WINDOW,
        _ => WINDOW,
    }
}

struct Window {
    start: Instant,
    length: Duration,
    used: u32,
}

impl Window {
    fn take(&mut self, now: Instant, limit: u32) -> bool {
        if self.over(now) {
            self.start = now;
            self.used = 0;
        }
        self.used += 1;
        self.used <= limit
    }

    fn over(&self, now: Instant) -> bool {
        now.duration_since(self.start) >= self.length
    }
}

#[derive(Default)]
struct Ledger {
    visitors: HashMap<(String, &'static str), Window>,
    site: HashMap<&'static str, Window>,
}

static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);

pub(super) fn forget() {
    if let Some(ledger) = LEDGER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let now = Instant::now();
        ledger.visitors.retain(|_, window| !window.over(now));
    }
}

/// Count one action and say whether it is still within both allowances.
pub(super) fn allow(visitor: &str, action: &'static str) -> bool {
    allow_at(visitor, action, Instant::now())
}

fn allow_at(visitor: &str, action: &'static str, now: Instant) -> bool {
    let (each, all) = allowance(action);
    let mut ledger = LEDGER.lock().unwrap_or_else(|e| e.into_inner());
    let ledger = ledger.get_or_insert_with(Ledger::default);
    if ledger.visitors.len() >= VISITORS {
        ledger.visitors.retain(|_, window| !window.over(now));
        if ledger.visitors.len() >= VISITORS {
            ledger.visitors.clear();
        }
    }
    let fresh = || Window {
        start: now,
        length: window(action),
        used: 0,
    };
    ledger
        .visitors
        .entry((visitor.to_owned(), action))
        .or_insert_with(fresh)
        .take(now, each)
        && ledger
            .site
            .entry(action)
            .or_insert_with(fresh)
            .take(now, all)
}

/// The seconds until this visitor's allowance for an action renews.
pub(super) fn renews(visitor: &str, action: &'static str) -> u64 {
    let now = Instant::now();
    let ledger = LEDGER.lock().unwrap_or_else(|e| e.into_inner());
    let own = ledger
        .as_ref()
        .and_then(|ledger| ledger.visitors.get(&(visitor.to_owned(), action)));
    let left = own.map_or(WINDOW, |w| {
        w.length.saturating_sub(now.duration_since(w.start))
    });
    left.as_secs() + 1
}

/// Search engines and link previews read pages but never start lookups.
pub(super) fn crawler(agent: &str) -> bool {
    let agent = agent.to_ascii_lowercase();
    agent.is_empty()
        || [
            "bot",
            "crawl",
            "indexer",
            "spider",
            "slurp",
            "facebookexternalhit",
            "embedly",
            "preview",
            "headless",
            "lighthouse",
            "curl/",
            "wget/",
            "python-",
            "go-http-client",
        ]
        .iter()
        .any(|word| agent.contains(word))
}

/// The name that a crawler gives itself, such as `bingbot`.
pub(super) fn bot(agent: &str) -> Option<&str> {
    if agent.is_empty() || !crawler(agent) {
        return None;
    }
    let named = agent
        .split([' ', ';', '(', ')', ','])
        .filter_map(|word| word.split('/').next())
        .map(|word| word.split('~').next().unwrap_or(word))
        .filter(|word| !word.starts_with("http") && !word.starts_with('+'))
        .filter(|word| !matches!(*word, "" | "compatible" | "Mozilla"));
    let ours = |word: &&str| crawler(word) || word.to_ascii_lowercase().contains("search");
    Some(
        named
            .clone()
            .find(ours)
            .or_else(|| named.clone().next())
            .map_or("crawler", |word| word.get(..40).unwrap_or(word)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crawlers_go_by_their_own_name() {
        for (agent, name) in [
            (
                "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
                "Googlebot",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0) Chrome/159.0.0.0 Safari/537.36 (compatible; meta-webindexer/1.1 (+https://developers.facebook.com/docs/sharing/webmasters/crawler))",
                "meta-webindexer",
            ),
            (
                "Mozilla/5.0 (compatible; SemrushBot/7~bl; +http://www.semrush.com/bot.html)",
                "SemrushBot",
            ),
            ("curl/8.4.0", "curl"),
        ] {
            assert_eq!(bot(agent), Some(name), "{agent}");
        }
        assert_eq!(bot("Mozilla/5.0 (Macintosh) Safari/605.1.15"), None);
    }

    #[test]
    fn a_crawler_reads_two_pages_a_second() {
        let start = Instant::now();
        for _ in 0..120 {
            assert!(allow_at("Examplebot", "crawl", start));
        }
        assert!(!allow_at("Examplebot", "crawl", start));
        assert!(allow_at("Otherbot", "crawl", start));
    }

    #[test]
    fn each_visitor_has_an_allowance_that_renews_every_minute() {
        let start = Instant::now();
        for _ in 0..12 {
            assert!(allow_at("203.0.113.7", "queue", start));
        }
        assert!(!allow_at("203.0.113.7", "queue", start));
        assert!(allow_at("203.0.113.8", "queue", start));
        assert!(allow_at("203.0.113.7", "queue", start + WINDOW));
    }

    #[test]
    fn searches_of_a_store_renew_every_hour() {
        let start = Instant::now();
        for _ in 0..5_000 {
            assert!(allow_at("203.0.113.9", "stores", start));
        }
        assert!(!allow_at("203.0.113.9", "stores", start + WINDOW));
        assert!(allow_at("203.0.113.10", "stores", start + WINDOW));
        assert!(allow_at("203.0.113.9", "stores", start + 60 * WINDOW));
    }

    #[test]
    fn crawlers_and_scripts_never_start_lookups() {
        for agent in [
            "",
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; bingbot/2.0)",
            "facebookexternalhit/1.1",
            "Mozilla/5.0 HeadlessChrome/120.0",
            "curl/8.4.0",
        ] {
            assert!(crawler(agent), "{agent}");
        }
        assert!(!crawler(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15 Version/17.0 Safari/605.1.15"
        ));
    }
}
