//! What each ClickHouse query costs, for finding the ones that load the
//! server. One line a minute with debug logging, the most expensive first.

use std::{
    collections::HashMap,
    fmt::Write,
    panic::Location,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Cost {
    calls: u64,
    failed: u64,
    ms: u64,
    max_ms: u64,
    server_ms: u64,
    rows: u64,
    read: u64,
    bytes: u64,
}

struct Minute {
    since: Instant,
    queries: HashMap<(&'static str, u32, String), Cost>,
}

static MINUTE: Mutex<Option<Minute>> = Mutex::new(None);

/// One query, counted when dropped, so that one given up on counts too.
pub(super) struct Query {
    caller: &'static Location<'static>,
    label: String,
    started: Instant,
    server_ms: u64,
    rows: u64,
    read: u64,
    /// Sent or received, whichever is the data.
    pub bytes: u64,
    pub done: bool,
}

impl Query {
    pub fn new(caller: &'static Location<'static>, sql: &str) -> Self {
        Self {
            caller,
            label: label(sql),
            started: Instant::now(),
            server_ms: 0,
            rows: 0,
            read: 0,
            bytes: 0,
            done: false,
        }
    }

    /// The server's own count of what it read for this query.
    pub fn summary(&mut self, headers: &reqwest::header::HeaderMap) {
        let Some(summary) = headers
            .get("X-ClickHouse-Summary")
            .and_then(|v| serde_json::from_slice::<serde_json::Value>(v.as_bytes()).ok())
        else {
            return;
        };
        let number = |name: &str| {
            summary[name]
                .as_str()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        self.server_ms = number("elapsed_ns") / 1_000_000;
        self.rows = number("read_rows");
        self.read = number("read_bytes");
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        let ms = self.started.elapsed().as_millis() as u64;
        let mut minute = MINUTE.lock().unwrap_or_else(PoisonError::into_inner);
        let minute = minute.get_or_insert_with(|| Minute {
            since: Instant::now(),
            queries: HashMap::new(),
        });
        let cost = minute
            .queries
            .entry((
                self.caller.file(),
                self.caller.line(),
                std::mem::take(&mut self.label),
            ))
            .or_default();
        cost.calls += 1;
        cost.failed += u64::from(!self.done);
        cost.ms += ms;
        cost.max_ms = cost.max_ms.max(ms);
        cost.server_ms += self.server_ms;
        cost.rows += self.rows;
        cost.read += self.read;
        cost.bytes += self.bytes;
        if minute.since.elapsed() >= Duration::from_secs(60) {
            report(minute);
        }
    }
}

fn report(minute: &mut Minute) {
    let seconds = minute.since.elapsed().as_secs();
    minute.since = Instant::now();
    let mut queries: Vec<_> = minute.queries.drain().collect();
    queries.sort_by_key(|(_, cost)| std::cmp::Reverse(cost.ms));
    let (calls, ms, read) = queries.iter().fold((0, 0, 0), |sum, (_, c)| {
        (sum.0 + c.calls, sum.1 + c.ms, sum.2 + c.read)
    });
    let mut top = String::new();
    for ((file, line, label), c) in queries.iter().take(12) {
        let _ = write!(
            top,
            "| {file}:{line} [{label}] n={} fail={} ms={} max={} server_ms={} rows={} read_mb={} bytes={} ",
            c.calls,
            c.failed,
            c.ms,
            c.max_ms,
            c.server_ms,
            c.rows,
            c.read >> 20,
            c.bytes,
        );
    }
    tracing::debug!(
        seconds,
        calls,
        ms,
        read_mb = read >> 20,
        %top,
        "clickhouse cost"
    );
}

/// The statement, its tables and the start of its condition, without values.
fn label(sql: &str) -> String {
    let words: Vec<&str> = sql.split_whitespace().collect();
    let mut label = words.first().copied().unwrap_or("").to_owned();
    for pair in words.windows(2) {
        if ["FROM", "JOIN", "INTO"].contains(&pair[0]) && !pair[1].starts_with('(') {
            let table = pair[1].trim_end_matches([')', ',']);
            let _ = write!(label, " {table}");
            if label.len() > 100 {
                break;
            }
        }
    }
    if words.contains(&"FINAL") {
        label.push_str(" FINAL");
    }
    if let Some(at) = words.iter().position(|w| *w == "WHERE" || *w == "PREWHERE") {
        for word in words[at..].iter().take(10) {
            label.push(' ');
            // Lists written into the statement would make each one its own.
            if word.len() > 40 || word.starts_with('\'') {
                label.push('?');
            } else {
                label.push_str(word);
            }
        }
    }
    label
}
