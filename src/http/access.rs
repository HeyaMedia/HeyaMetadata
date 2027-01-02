//! One log line for each request: what was asked, by what kind of program, and
//! what it got. It names a record of the public catalogue. It never holds an
//! address, a key, a search or the version of a media server.
use super::*;
use axum::http::{HeaderMap, Method, Uri};
use std::{cell::RefCell, time::Duration};

tokio::task_local! { static NOTE: RefCell<String>; }

/// Say what this request is about, for its log line: a public title or a count.
pub(crate) fn note(text: impl std::fmt::Display) {
    let _ = NOTE.try_with(|note| *note.borrow_mut() = one_line(&text.to_string()));
}

/// Titles come from outside. A line break would forge a line of the log.
fn one_line(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
}

/// Run a request and give what was noted about it.
pub(super) async fn noted<F: Future>(work: F) -> (F::Output, String) {
    NOTE.scope(RefCell::default(), async {
        let out = work.await;
        (out, NOTE.with(RefCell::take))
    })
    .await
}

/// The program that asks, without its version. Crawlers go by their own name.
pub(super) fn program(headers: &HeaderMap) -> String {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if agent.is_empty() {
        return "unnamed".into();
    }
    if let Some(name) = browse::bot(agent) {
        return format!("bot {name}");
    }
    if agent.starts_with("Mozilla/") {
        return "browser".into();
    }
    name(agent)
}

/// The name before the version, as in `heyarr/0.1.0`.
fn name(agent: &str) -> String {
    agent
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect()
}

/// A page of the catalogue has a public address. Elsewhere only the route is
/// named, since an address can hold a search, a receipt or a signed grant.
fn place<'a>(route: &'a str, uri: &'a Uri) -> &'a str {
    if route == "/catalog/{id}" || route == "/catalog/{id}/graph" {
        uri.path()
    } else {
        route
    }
}

/// What is asked all the time and says nothing when it went well.
fn quiet(route: &str) -> bool {
    route.starts_with("/health/")
        || route.starts_with("/fonts/")
        || route.starts_with("/images/")
        || route.ends_with("/enrichment")
        || [".js", ".css", ".svg", ".ico"]
            .iter()
            .any(|end| route.ends_with(end))
}

pub(super) struct Line<'a> {
    pub id: &'a str,
    pub method: &'a Method,
    pub route: &'a str,
    pub uri: &'a Uri,
    pub by: &'a str,
    pub about: &'a str,
    pub status: StatusCode,
    pub took: Duration,
}

impl Line<'_> {
    pub(super) fn write(&self) {
        let (status, ms) = (self.status.as_u16(), self.took.as_millis() as u64);
        let place = place(self.route, self.uri);
        let about = (!self.about.is_empty()).then_some(self.about);
        // The ID finds the answer that a person reports. It is of use for a fault.
        let id = (status >= 400).then_some(self.id);
        macro_rules! line {
            ($level:ident) => {
                tracing::$level!(target: "heya_metadata::http", by = self.by, about, id,
                    "{} {place} {status} {ms} ms", self.method)
            };
        }
        if status >= 500 {
            line!(warn);
        } else if quiet(self.route) && status < 400 && ms < 1_000 {
            line!(debug);
        } else {
            line!(info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(agent: &str) -> String {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, agent.parse().unwrap());
        program(&headers)
    }

    #[test]
    fn a_program_is_named_without_its_version() {
        assert_eq!(program(&HeaderMap::new()), "unnamed");
        assert_eq!(by("heyarr/0.1.0"), "heyarr");
        assert_eq!(
            by(
                "Mozilla/5.0 (X11; Linux x86_64) Chrome/149.0.0.0 Safari/537.36 (compatible; Epochal-Search/1.0; +https://crawler.example)"
            ),
            "bot Epochal-Search"
        );
        assert_eq!(
            by("Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Safari/605.1.15"),
            "browser"
        );
    }

    #[test]
    fn only_public_pages_show_their_address() {
        let uri: Uri = "/catalog/7?q=secret".parse().unwrap();
        assert_eq!(place("/catalog/{id}", &uri), "/catalog/7");
        let uri: Uri = "/v1/lookups/secret".parse().unwrap();
        assert_eq!(
            place("/v1/lookups/{request_id}", &uri),
            "/v1/lookups/{request_id}"
        );
    }

    #[tokio::test]
    async fn a_note_is_one_line() {
        let ((), text) = noted(async { note("A\nB") }).await;
        assert_eq!(text, "AB");
    }
}
