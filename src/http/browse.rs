//! The catalogue website. Record detail reads share the API enrichment path.
use super::ApiError;
use std::sync::LazyLock;
mod audio;
mod availability;
pub(super) mod cache;
pub(super) mod companies;
mod data;
mod discography;
mod gallery;
pub(super) mod genres;
pub(super) mod graph;
mod home;
mod images;
pub(super) mod kept;
mod language;
mod limits;
mod musicbrainz;
use images::{backdrop, original, preview, thumbnail, tmdb};
mod outlets;
mod progress;
mod record;
mod schema;
mod search;
mod sections;
mod share;
mod sites;
mod song;
mod studios;
mod tracks;
mod youtube;
use super::ui::{self, active, esc, icon, plural};
use crate::catalog::{
    self,
    model::{Detail, Image, Rating},
};
use axum::{
    Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, Response},
    routing::get,
};
use serde::Deserialize;
use sqlx::PgPool;
use std::fmt::Write;
use std::time::Duration;
use uuid::Uuid;

// One catalogue for every deployment. Playback, previews and lookups work for
// every visitor. Reviewing editions and reading the evidence tabs are for the
// operator, decided on each request from where it came from.
tokio::task_local! { static OPERATOR: bool; }

// A saved album can be indexed while its track list is still arriving.
#[derive(Default)]
struct PagePolicy {
    hidden: std::cell::Cell<bool>,
    changing: std::cell::Cell<bool>,
}

tokio::task_local! { static PAGE_POLICY: PagePolicy; }

/// Keep the page being rendered out of search results: an unsaved preview, a
/// search, or a record known only from the MusicBrainz mirror. Crawlers still
/// read it and follow its links.
pub(super) fn noindex() {
    let _ = PAGE_POLICY.try_with(|page| page.hidden.set(true));
}

fn changing() {
    let _ = PAGE_POLICY.try_with(|page| page.changing.set(true));
}

/// Whether the current request comes from the operator.
pub(super) fn operator() -> bool {
    OPERATOR.try_with(|operator| *operator).unwrap_or(false)
}

/// Mark each request as the operator's or a visitor's for the handlers below.
/// The operator sits at the server itself: a loopback connection to a loopback
/// Host with no proxy in between. Proxies add their own forwarding headers.
pub(super) async fn identify(req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|peer| peer.0.ip().is_loopback());
    let operator = peer
        && local_host(req.headers()).is_some()
        && !FORWARDED
            .iter()
            .any(|name| req.headers().contains_key(*name));
    OPERATOR.scope(operator, next.run(req)).await
}

const FORWARDED: [&str; 5] = [
    "cf-connecting-ip",
    "cf-ray",
    "forwarded",
    "x-forwarded-for",
    "x-real-ip",
];

/// A request sent by one of the catalogue's own pages: its origin is the host
/// it asked, or the public site.
fn same_site(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| {
            origin == format!("http://{host}") || origin == format!("https://{host}")
        })
        || origin == ui::public_origin()
}

/// Who is asking, for the per-visitor allowance.
fn visitor(req: &Request) -> String {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|peer| peer.0.ip());
    address(req.headers(), peer)
}

/// Whether a connection comes from a network of our own, where the proxy is:
/// loopback, a private network or Tailscale.
fn proxy(peer: std::net::IpAddr) -> bool {
    match peer.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || (a == 100 && (64..128).contains(&b))
        }
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.segments()[0] & 0xfe00 == 0xfc00,
    }
}

/// Where Cloudflare connects from, as published at cloudflare.com/ips.
const CLOUDFLARE: &str = "173.245.48.0/20,103.21.244.0/22,103.22.200.0/22,103.31.4.0/22,
    141.101.64.0/18,108.162.192.0/18,190.93.240.0/20,188.114.96.0/20,197.234.240.0/22,
    198.41.128.0/17,162.158.0.0/15,104.16.0.0/13,104.24.0.0/14,172.64.0.0/13,131.0.72.0/22,
    2400:cb00::/32,2606:4700::/32,2803:f800::/32,2405:b500::/32,2405:8100::/32,2a06:98c0::/29,
    2c0f:f248::/32";

/// Whose word about a visitor is taken: `HEYA_METADATA_CLOUDFLARE_RANGES`,
/// or the published ranges.
static EDGES: LazyLock<Vec<(std::net::IpAddr, u32)>> = LazyLock::new(|| {
    let set = std::env::var("HEYA_METADATA_CLOUDFLARE_RANGES").ok();
    ranges(set.as_deref().unwrap_or(CLOUDFLARE))
});

/// Networks written as address/bits, with commas between. What is not one is
/// left out, so that a mistake trusts nobody more.
fn ranges(list: &str) -> Vec<(std::net::IpAddr, u32)> {
    list.split(',')
        .filter_map(|range| {
            let (address, bits) = range.trim().split_once('/')?;
            let address: std::net::IpAddr = address.parse().ok()?;
            let bits: u32 = bits.parse().ok()?;
            let most = if address.is_ipv4() { 32 } else { 128 };
            (bits > 0 && bits <= most).then_some((address, bits))
        })
        .collect()
}

pub(super) fn edge(address: std::net::IpAddr) -> bool {
    use std::net::IpAddr::{V4, V6};
    let address = address.to_canonical();
    EDGES.iter().any(|&(range, bits)| match (range, address) {
        (V4(range), V4(address)) => (range.to_bits() ^ address.to_bits()) >> (32 - bits) == 0,
        (V6(range), V6(address)) => (range.to_bits() ^ address.to_bits()) >> (128 - bits) == 0,
        _ => false,
    })
}

/// The address of who asks. Only a proxy is believed about somebody else's. It
/// adds what it saw at the end of `x-forwarded-for`; what stands before that,
/// anybody can write. `cf-connecting-ip` passes a proxy from anybody, so it is
/// believed when what the proxy saw is Cloudflare, or when it names nothing.
fn address(headers: &axum::http::HeaderMap, peer: Option<std::net::IpAddr>) -> String {
    let said = |name: &str| {
        peer.filter(|peer| proxy(*peer))?;
        let value = headers.get_all(name).iter().next_back()?.to_str().ok()?;
        value
            .rsplit(',')
            .next()?
            .trim()
            .parse::<std::net::IpAddr>()
            .ok()
    };
    let seen = said("x-forwarded-for");
    let cloudflare = seen.is_none_or(edge);
    cloudflare
        .then(|| said("cf-connecting-ip"))
        .flatten()
        .or(seen)
        .or(peer)
        .map(counted)
        .unwrap_or_default()
}

/// What an address is counted as.
fn counted(address: std::net::IpAddr) -> String {
    match address.to_canonical() {
        // Whoever has one IPv6 address has all of its /64.
        std::net::IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", std::net::Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        v4 => v4.to_string(),
    }
}

/// The one address that Cloudflare vouches for, or none. The service connects
/// to it, so nothing weaker counts: the request came through our proxy, that
/// saw Cloudflare, and Cloudflare names one caller.
pub(super) fn vouched(
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> Option<std::net::IpAddr> {
    peer.filter(|peer| proxy(*peer))?;
    let seen = headers.get_all("x-forwarded-for").iter().next_back()?;
    let seen = seen.to_str().ok()?.rsplit(',').next()?.trim();
    seen.parse().ok().filter(|seen| edge(*seen))?;
    let mut named = headers.get_all("cf-connecting-ip").iter();
    let (Some(address), None) = (named.next(), named.next()) else {
        return None;
    };
    let address: std::net::IpAddr = address.to_str().ok()?.trim().parse().ok()?;
    Some(address.to_canonical())
}

/// Count one question about a caller's own address or port.
pub(super) fn may_reach(address: std::net::IpAddr) -> bool {
    limits::allow(&counted(address), "reach")
}

/// Count one document that a stranger has the service make. False when the
/// address, or all strangers together, have had too many.
pub(super) fn stranger_may_make(
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> bool {
    limits::allow(&address(headers, peer), "document")
}

/// The name of a crawler, or none for everybody else.
pub(super) fn bot(agent: &str) -> Option<&str> {
    limits::bot(agent)
}

pub(crate) fn forget_visitors() {
    limits::forget();
}

/// The visitor behind a request, for whoever counts them.
pub(crate) fn caller(headers: &axum::http::HeaderMap, peer: Option<std::net::IpAddr>) -> String {
    address(headers, peer)
}

/// Count one action of a visitor that starts provider work.
pub(super) fn visitor_may(visitor: &str, action: &'static str) -> bool {
    limits::allow(visitor, action)
}

/// Count one request of the public MusicBrainz API. After too many it gives
/// the seconds to wait.
pub(crate) fn may_ask_musicbrainz(caller: &str, search: bool) -> Result<(), u64> {
    let action = if search {
        "musicbrainz search"
    } else {
        "musicbrainz"
    };
    if limits::allow(caller, action) {
        return Ok(());
    }
    Err(limits::renews(caller, action))
}

#[cfg(test)]
mod address_tests {
    #[test]
    fn only_a_proxy_is_believed_about_an_address() {
        let ask = |peer: &str, name: &'static str, value: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            super::address(&headers, Some(peer.parse().unwrap()))
        };
        let visitor = "203.0.113.7";
        for peer in [
            "127.0.0.1",
            "10.42.0.9",
            "100.64.1.2",
            "::ffff:192.168.1.4",
            "fd00::5",
        ] {
            assert_eq!(ask(peer, "cf-connecting-ip", visitor), visitor, "{peer}");
            // The proxy appends. The first names are whatever was sent to it.
            let listed = format!("198.51.100.1, {visitor}");
            assert_eq!(ask(peer, "x-forwarded-for", &listed), visitor, "{peer}");
        }
        for (peer, itself) in [
            ("198.51.100.20", "198.51.100.20"),
            ("2001:db8::1", "2001:db8::/64"),
        ] {
            assert_eq!(ask(peer, "cf-connecting-ip", visitor), itself);
            assert_eq!(ask(peer, "x-forwarded-for", visitor), itself);
        }
        // All of one /64 are one, and the next one is another.
        let v6 = |address| ask("10.0.0.1", "cf-connecting-ip", address);
        assert_eq!(v6("2001:db8:1:2::1"), v6("2001:db8:1:2:ffff:ffff:ffff:9"));
        assert_ne!(v6("2001:db8:1:2::1"), v6("2001:db8:1:3::1"));

        // Behind a proxy that says what it saw, only Cloudflare is believed
        // about who it serves.
        let both = |seen: &str, said: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("x-forwarded-for", seen.parse().unwrap());
            headers.insert("cf-connecting-ip", said.parse().unwrap());
            super::address(&headers, Some("10.0.0.1".parse().unwrap()))
        };
        for edge in [
            "104.16.0.1",
            "172.71.255.255",
            "::ffff:162.158.3.4",
            "2606:4700::17",
        ] {
            assert_eq!(both(edge, visitor), visitor, "{edge}");
        }
        // A direct caller cannot choose what it is counted by.
        for caller in ["198.51.100.20", "104.32.0.1", "172.72.0.1"] {
            assert_eq!(both(caller, visitor), caller);
        }
    }
}

#[cfg(test)]
mod vouched_tests {
    #[test]
    fn only_cloudflare_through_the_proxy_vouches() {
        let ask = |peer: &str, seen: &[&str], named: &[&str]| {
            let mut headers = axum::http::HeaderMap::new();
            for value in seen {
                headers.append("x-forwarded-for", value.parse().unwrap());
            }
            for value in named {
                headers.append("cf-connecting-ip", value.parse().unwrap());
            }
            super::vouched(&headers, peer.parse().ok()).map(|ip| ip.to_string())
        };
        let caller = Some("8.8.8.8".to_owned());
        assert_eq!(ask("10.0.0.1", &["104.16.0.1"], &["8.8.8.8"]), caller);
        let mapped = ask("10.0.0.1", &["1.2.3.4, 104.16.0.1"], &["::ffff:8.8.8.8"]);
        assert_eq!(mapped, caller);
        for (peer, seen, named) in [
            // Straight to the service, or past Cloudflare to the proxy.
            ("104.16.0.1", &["104.16.0.1"][..], &["8.8.8.8"][..]),
            ("", &["104.16.0.1"], &["8.8.8.8"]),
            ("10.0.0.1", &["198.51.100.20"], &["8.8.8.8"]),
            ("10.0.0.1", &["104.16.0.1, 198.51.100.20"], &["8.8.8.8"]),
            ("10.0.0.1", &["104.16.0.1", "198.51.100.20"], &["8.8.8.8"]),
            // What `address` still takes.
            ("10.0.0.1", &[], &["8.8.8.8"]),
            ("10.0.0.1", &["104.16.0.1"], &[]),
            // Not exactly one address.
            ("10.0.0.1", &["104.16.0.1"], &["8.8.8.8", "8.8.8.8"]),
            ("10.0.0.1", &["104.16.0.1"], &["8.8.8.8, 1.2.3.4"]),
            ("10.0.0.1", &["104.16.0.1"], &["here"]),
        ] {
            assert_eq!(ask(peer, seen, named), None, "{peer} {seen:?} {named:?}");
        }
    }
}

/// Rank the lists that read whole tables before the first visitor asks for
/// them. They refresh in the background from then on.
pub async fn warm(pool: PgPool) {
    use genres::Scope;
    let checks = [
        genres::cards(&pool, Scope::Screen).await.err(),
        genres::cards(&pool, Scope::Music).await.err(),
        graph::suggested(&pool).await.err().map(Into::into),
    ];
    for error in checks.into_iter().flatten() {
        tracing::warn!(%error, "could not prepare a list");
    }
    if companies::ranking(&pool).await.is_err() {
        tracing::warn!("could not prepare the studios");
    }
}

pub fn routes() -> Router<PgPool> {
    let pages = Router::new()
        .route("/", get(home::landing))
        .route("/catalog", get(index))
        .route("/download", get(home::download))
        .route("/changelog", get(home::changelog))
        .route("/catalog/suggest", get(search::suggest))
        .route("/catalog/tiles", get(more))
        .route("/catalog/{id}", get(record::detail))
        .route("/catalog/{id}/enrichment", get(progress::status))
        .route("/catalog/{id}/enrichment/live", get(progress::updates))
        .route("/music/connections", get(graph::explore))
        .route("/music/brainz", get(musicbrainz::directory))
        .route("/music/brainz/{kind}/{id}", get(musicbrainz::page))
        .route("/catalog/{id}/graph", get(graph::page))
        .route("/catalog/{id}/graph.json", get(graph::data))
        .route("/share/{id}", get(share::page))
        .route("/providers", get(providers))
        .route("/genres", get(genres::screen))
        .route("/genres/{name}", get(genres::screen_genre))
        .route("/genres/{name}/tiles", get(genres::screen_tiles))
        .route("/music/genres", get(genres::music))
        .route("/music/genres/{name}", get(genres::music_genre))
        .route("/music/genres/{name}/tiles", get(genres::music_tiles))
        .route("/studios", get(companies::index))
        .route("/studios/{scheme}/{kind}/{value}", get(companies::page))
        .route(
            "/studios/{scheme}/{kind}/{value}/tiles",
            get(companies::tiles),
        );
    let actions = Router::new()
        .route("/catalog/{id}/queue", axum::routing::post(tracks::queue))
        .route(
            "/catalog/{parent}/youtube/{id}",
            get(youtube::status).post(youtube::request),
        )
        .route(
            "/catalog/{parent}/preview/{id}",
            get(audio::status).post(audio::request),
        )
        .route(
            "/catalog/{id}/grouping",
            axum::routing::post(discography::review),
        )
        .route("/share/{id}/deezer", axum::routing::post(share::deezer))
        .route_layer(middleware::from_fn(actions));
    pages
        .merge(actions)
        .route_layer(middleware::from_fn(page_headers))
        // A picture says itself how long it holds.
        .route("/share/{id}/preview.jpg", get(share::preview))
        .route("/share/{id}/colors.css", get(share::colors))
}

pub(super) fn local_host(headers: &axum::http::HeaderMap) -> Option<axum::http::uri::Authority> {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())?;
    (matches!(host.host(), "localhost" | "127.0.0.1" | "[::1]") && !host.as_str().contains('@'))
        .then_some(host)
}

/// The catalogue's content security policy, for its pages and its error pages.
const CSP: &str = "default-src 'none'; connect-src 'self'; media-src https://cdnt-preview.dzcdn.net; frame-src https://www.youtube-nocookie.com; style-src 'self'; script-src 'self'; font-src 'self'; img-src 'self' https://i.ytimg.com https://image.tmdb.org https://coverartarchive.org https://archive.org https://*.archive.org https://cdn-images.dzcdn.net https://e-cdns-images.dzcdn.net https://resources.tidal.com https://assets.fanart.tv https://r2.theaudiodb.com https://i.discogs.com https://artworks.thetvdb.com https://static.tvmaze.com https://s4.anilist.co https://media.kitsu.app https://*.mzstatic.com; frame-ancestors 'none'; form-action 'self'; base-uri 'none'";

/// A browser that meets an error sees a page in the site's layout with the
/// same status. Scripts and API clients keep the JSON problem.
pub(super) async fn errors(req: Request, next: Next) -> Response {
    let browser = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    let response = next.run(req).await;
    let status = response.status();
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| {
            // Handler problems are JSON. Axum's own rejections are plain text.
            v.as_bytes().starts_with(b"application/json") || v.as_bytes().starts_with(b"text/plain")
        });
    if !browser || !json || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap_or_default();
    let code = serde_json::from_slice::<super::Problem>(&body)
        .map(|p| p.code)
        .unwrap_or_default();
    let mut page = axum::response::IntoResponse::into_response(error_page(status, &code));
    *page.status_mut() = status;
    let headers = page.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    page
}

fn error_page(status: StatusCode, code: &str) -> Html<String> {
    let (title, text) = match status.as_u16() {
        404 => (
            "Nothing here",
            "This address is not in the catalogue. It may have moved, or the link may be mistyped.",
        ),
        400 | 422 => (
            "That address does not look right",
            "Part of the request could not be read. Check the link and try again.",
        ),
        403 => (
            "Not available here",
            "This action is not open to this request.",
        ),
        429 => (
            "Slow down a little",
            "Too many requests came from here in a short time. Try again in a while.",
        ),
        408 | 504 => (
            "That took too long",
            "The catalogue did not answer in time. Try again in a moment.",
        ),
        503 => (
            "The catalogue is taking a break",
            "It cannot reach its data right now. Try again shortly.",
        ),
        _ => (
            "Something went wrong",
            "The request could not be completed. Try again, or start from the catalogue.",
        ),
    };
    let mut out = format!(
        r#"<section class="error-page"><div class="error-code" aria-hidden="true">{}</div><div class="error-copy"><p class="eyebrow">Error {}{}</p><h1>{title}</h1><p>{text}</p>"#,
        status.as_u16(),
        status.as_u16(),
        if code.is_empty() {
            String::new()
        } else {
            format!(" · {}", esc(&code.replace('_', " ")))
        }
    );
    write!(
        out,
        r#"<form class="studio-search" role="search" action="/catalog">{}<input type="search" name="q" placeholder="Search the catalogue…" aria-label="Search the catalogue" maxlength="256" autocomplete="off"></form><div class="error-actions"><a class="action" href="/catalog">Browse the catalogue</a><a class="ghost" href="/">Go home</a></div>"#,
        icon("search")
    )
    .unwrap();
    out.push_str("</div></section>");
    let title = format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error")
    );
    ui::page(&title, "", "", out)
}

/// Actions start provider work, so each needs a request from one of the
/// catalogue's own pages, with the header a plain form or link cannot send.
/// Visitors have an allowance on top of the provider budgets, and crawlers
/// start nothing. Reviewing groupings changes the catalogue, so only the
/// operator may do it.
async fn actions(req: Request, next: Next) -> Result<Response, StatusCode> {
    let path = req.uri().path();
    let action = if path.ends_with("/grouping") {
        "review"
    } else if path.contains("/youtube/") {
        "youtube"
    } else if path.ends_with("/queue") {
        "queue"
    } else if path.contains("/preview/") || path.ends_with("/deezer") {
        "preview"
    } else {
        "lookup"
    };
    if action == "review" && !operator() {
        return Err(StatusCode::FORBIDDEN);
    }
    if req.method() == axum::http::Method::POST {
        if !same_site(req.headers())
            || req
                .headers()
                .get("x-heya-local")
                .is_none_or(|h| h != action)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if !operator() {
            let agent = req
                .headers()
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if limits::crawler(agent) {
                return Err(StatusCode::FORBIDDEN);
            }
            if !limits::allow(&visitor(&req), action) {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
        }
    }
    Ok(next.run(req).await)
}

/// Visitors' saved pages may be cached for a few minutes, by browsers and by
/// the proxy, and revalidated by their tag. Previews, pages for the operator
/// and action states change at any moment, so none of them is stored.
async fn page_headers(req: Request, next: Next) -> Response {
    if let Some(name) = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|agent| bot(agent.to_str().ok()?))
        && !operator()
        && !limits::allow(name, "crawl")
    {
        let wait = limits::renews(name, "crawl");
        return axum::response::IntoResponse::into_response((
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::RETRY_AFTER, wait.to_string()),
                (header::CACHE_CONTROL, "private, no-store".into()),
            ],
        ));
    }
    // The page of one record. Lists change with records that are not in them.
    let record = req
        .uri()
        .path()
        .strip_prefix("/catalog/")
        .is_some_and(|id| id.parse::<uuid::Uuid>().is_ok())
        .then(|| {
            req.uri()
                .path_and_query()
                .map(|at| super::ui::public(at.as_str()))
        })
        .flatten();
    // A new release shows soon, also where nobody has looked for hours.
    let releases = matches!(req.uri().path(), "/download" | "/changelog");
    let get = req.method() == axum::http::Method::GET;
    let tag = req.headers().get(header::IF_NONE_MATCH).cloned();
    let (mut res, hidden, changing) = PAGE_POLICY
        .scope(PagePolicy::default(), async {
            let res = next.run(req).await;
            PAGE_POLICY.with(|page| (res, page.hidden.get(), page.changing.get()))
        })
        .await;
    if hidden {
        res.headers_mut()
            .insert("x-robots-tag", header::HeaderValue::from_static("noindex"));
    }
    // A proxy can serve a cached lookup button even after the status endpoint
    // reports ready. Keep transient HTML out of both browser and edge caches.
    let page = get
        && !operator()
        && !hidden
        && !changing
        && res.status() == StatusCode::OK
        && res
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if page {
        let (mut parts, body) = res.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let etag = format!(
            "W/\"{}\"",
            hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&body)[..12])
        );
        // A look at a page also brings its record up to date, so even one that
        // nothing changed is asked for again after a week.
        if let Some(address) = record
            && crate::edge::note(&address, &body, true).await
        {
            parts.headers.insert(
                "cdn-cache-control",
                header::HeaderValue::from_static(
                    "public, max-age=604800, stale-while-revalidate=86400, stale-if-error=604800",
                ),
            );
            let tag = crate::edge::tag(&address);
            parts
                .headers
                .insert("cache-tag", header::HeaderValue::from_str(&tag).unwrap());
        }
        let fresh = tag.as_ref().is_some_and(|t| {
            t.to_str().is_ok_and(|t| {
                t.split(',')
                    .any(|t| t.trim() == "*" || t.trim().trim_start_matches("W/") == &etag[2..])
            })
        });
        parts.headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(if releases {
                "public, max-age=300, stale-while-revalidate=60"
            } else {
                "public, max-age=300, stale-while-revalidate=86400"
            }),
        );
        // Watch offers follow the visitor's region.
        parts.headers.insert(
            header::VARY,
            header::HeaderValue::from_static("Accept-Language"),
        );
        parts
            .headers
            .insert(header::ETAG, header::HeaderValue::from_str(&etag).unwrap());
        res = if fresh {
            parts.status = StatusCode::NOT_MODIFIED;
            parts.headers.remove(header::CONTENT_TYPE);
            Response::from_parts(parts, axum::body::Body::empty())
        } else {
            Response::from_parts(parts, axum::body::Body::from(body))
        };
    } else {
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("private, no-store"),
        );
    }
    res.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    res
}

fn label(kind: &str) -> &'static str {
    match kind {
        "movie" => "Movie",
        "tv" => "TV show",
        "anime" => "Anime",
        "collection" => "Collection",
        "episode" => "Episode",
        "anime_episode" => "Anime episode",
        "season" => "Season",
        "anime_season" => "Anime season",
        "artist" => "Artist",
        "release" => "Release",
        "release_group" => "Album",
        "recording" => "Recording",
        "work" => "Composition",
        "book" => "Book",
        "audiobook" => "Audiobook",
        "person" => "Person",
        _ => musicbrainz::kind_name(kind).unwrap_or("Record"),
    }
}

fn group(kind: &str) -> &'static str {
    match kind {
        "movie" => "movies",
        "collection" => "collections",
        "anime" | "anime_episode" | "anime_season" => "anime",
        "tv" | "season" | "episode" => "tv",
        "person" => "people",
        "book" | "audiobook" => "books",
        _ => "music",
    }
}
fn glyph(kind: &str) -> &'static str {
    match group(kind) {
        "movies" => "movie",
        "collections" => "layers",
        "books" => "docs",
        "music" if matches!(kind, "release" | "release_group" | "recording") => "album",
        "music" => "music",
        "people" => "person",
        "anime" => "anime",
        _ => "tv",
    }
}
pub(super) const GROUPS: [(&str, &str, &str); 8] = [
    ("", "All", "grid"),
    ("movies", "Movies", "movie"),
    ("tv", "TV Shows", "tv"),
    ("anime", "Anime", "anime"),
    ("music", "Music", "music"),
    ("books", "Books", "docs"),
    ("people", "People", "person"),
    ("collections", "Collections", "layers"),
];
fn group_name(key: &str) -> &'static str {
    GROUPS
        .iter()
        .find(|r| r.0 == key)
        .map(|r| r.1)
        .unwrap_or("All")
}
fn cover(art: &[Image]) -> Option<String> {
    art.iter()
        .filter(|a| {
            matches!(
                a.category.as_str(),
                "poster"
                    | "movieposter"
                    | "tvposter"
                    | "front"
                    | "profile"
                    | "artistthumb"
                    | "still"
                    | "cover"
                    | "entry_poster"
            )
        })
        .filter_map(|a| thumbnail(a).map(|url| (a, url)))
        .min_by_key(|(a, _)| {
            (
                match a.language.as_deref() {
                    Some("en" | "en-US") => 0,
                    None | Some("und" | "xx") => 1,
                    _ => 2,
                },
                std::cmp::Reverse(a.likes.unwrap_or(0)),
                !matches!(a.source.as_str(), "tmdb" | "deezer" | "tidal"),
                a.category != "poster",
                std::cmp::Reverse(a.width),
            )
        })
        .map(|(_, url)| url)
}
fn vinyl(name: &str) -> String {
    sleeve(name, "")
}

fn sleeve(name: &str, image: &str) -> String {
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(3)
        .collect();
    format!(
        r#"<span class="art square vinyl" aria-hidden="true"><span>{}</span>{image}</span>"#,
        esc(&initials)
    )
}

fn artist_sleeve(row: &data::Tile, lazy: bool) -> String {
    let hint = row.artist_preview;
    let portrait = hint.deezer.and_then(cache::artist_portrait);
    let release = hint
        .group
        .and_then(|id| sections::archive("release_group", "musicbrainz", &id.to_string()));
    let loading = if lazy { r#" loading="lazy""# } else { "" };
    let image = match (portrait, release) {
        (Some(src), fallback) => {
            let alternate = fallback
                .map(|url| format!(r#" data-cover="{}""#, esc(&url)))
                .unwrap_or_default();
            format!(
                r#"<img{loading} src="{}" alt="" title="Artist image from Deezer"{alternate}>"#,
                esc(&src)
            )
        }
        (None, Some(src)) => format!(
            r#"<img{loading} src="{}" alt="" title="Release cover from Cover Art Archive">"#,
            esc(&src)
        ),
        _ => return vinyl(&row.title),
    };
    sleeve(&row.title, &image)
}
fn poster(url: Option<&str>, kind: &str, lazy: bool) -> String {
    let image = url
        .map(|url| {
            format!(
                r#"<img {} src="{}" alt="">"#,
                if lazy { "loading=\"lazy\"" } else { "" },
                esc(url)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<span class="art {}">{}{image}</span>"#,
        shape(kind),
        icon(glyph(kind))
    )
}
/// The large artwork at the top of a record. It loads first and is described,
/// because no other image on the page names the record.
fn hero(url: Option<&str>, kind: &str, title: &str) -> String {
    let image = url
        .map(|url| {
            let what = match kind {
                "artist" | "person" => "photo",
                "release" | "release_group" | "recording" => "cover",
                "episode" | "anime_episode" => "still",
                _ => "poster",
            };
            format!(
                r#"<img src="{}" alt="{} {what}" fetchpriority="high">"#,
                esc(url),
                esc(title)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<span class="art {}">{}{image}</span>"#,
        shape(kind),
        icon(glyph(kind))
    )
}
/// A heavily blurred copy of the artwork that tints the top of the page.
fn ambient(url: Option<&str>) -> String {
    url.map(|url| {
        format!(
            r#"<div class="ambient" aria-hidden="true"><img src="{}" alt="" decoding="async"></div>"#,
            esc(url)
        )
    })
    .unwrap_or_default()
}
fn shape(kind: &str) -> &'static str {
    match kind {
        "artist" | "recording" | "work" | "release" | "release_group" => "square",
        "episode" | "anime_episode" => "still",
        _ => "portrait",
    }
}
fn score(ratings: &[Rating]) -> Option<&Rating> {
    ratings
        .iter()
        .find(|r| r.system == "Internet Movie Database")
        .or_else(|| ratings.iter().find(|r| r.system == "TMDB"))
        .or_else(|| ratings.first())
}
fn score_html(r: &Rating) -> String {
    format!(
        r#"<span class="rating" title="{} · {} out of {}">{}{:.1}{}</span>"#,
        esc(&r.system),
        r.value,
        r.scale,
        icon("star"),
        r.value,
        if r.scale == 10.0 {
            String::new()
        } else {
            format!("/{}", r.scale)
        }
    )
}
fn time(minutes: i32) -> String {
    if minutes >= 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    }
}
fn duration(ms: i64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
pub(crate) fn summary(detail: &Detail) -> Option<String> {
    match detail {
        Detail::Movie(f) => f.runtime.map(time),
        Detail::Tv(s) | Detail::Anime(s) => s.seasons.map(|n| plural(n, "season")),
        Detail::Episode(e) | Detail::AnimeEpisode(e) => {
            Some(format!("S{:02} E{:02}", e.season, e.episode))
        }
        Detail::Season(s) | Detail::AnimeSeason(s) => s.episode_count.map(|n| plural(n, "episode")),
        Detail::Artist(a) => a.area.clone(),
        Detail::Person(p) => p.department.clone(),
        Detail::Release(r) => r
            .country
            .as_deref()
            .map(|code| if code == "XW" { "Worldwide" } else { code }.to_owned()),
        Detail::Recording(r) => r.duration_ms.map(duration),
        Detail::Work(w) => w.category.clone(),
        Detail::Book(b) | Detail::Audiobook(b) => b.authors.first().cloned(),
        _ => None,
    }
}
/// A genre's page, which shows every title in it. Music genres have their own.
fn genre_path(scope: genres::Scope, genre: &str) -> String {
    let mut uri = reqwest::Url::parse("http://localhost").expect("fixed URL");
    uri.set_path(scope.base());
    uri.path_segments_mut().expect("base URL").push(genre);
    uri.as_str()["http://localhost".len()..].to_owned()
}
fn genre_href(scope: genres::Scope, genre: &str) -> String {
    esc(&genre_path(scope, genre))
}
fn genre_link(scope: genres::Scope, genre: &str) -> String {
    format!(
        r#"<a class="genre" href="{}">{}</a>"#,
        genre_href(scope, genre),
        esc(genre)
    )
}
/// Music genres are browsed apart from films, shows and anime.
fn genre_scope(kind: &str) -> genres::Scope {
    if group(kind) == "music" {
        genres::Scope::Music
    } else {
        genres::Scope::Screen
    }
}
fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters")
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Filters {
    q: String,
    group: String,
    provider: String,
    /// Matched case-insensitively, as providers capitalise genres differently.
    genre: String,
    sort: String,
    offset: i64,
    /// Tiles per request. The page sends PAGE; the browser asks for more as it scrolls.
    limit: i64,
}
impl Filters {
    fn limit(&self) -> i64 {
        if self.limit == 0 { PAGE } else { self.limit }
    }
    /// Normalises the filters and rejects anything out of range.
    fn check(&mut self) -> Result<(), ApiError> {
        if self.sort.is_empty() {
            self.sort = Self::default_sort(&self.group).into()
        }
        self.q = self.q.trim().to_owned();
        self.genre = self.genre.trim().to_owned();
        if self.q.len() > 256
            || self.provider.len() > 64
            || self.genre.len() > 80
            || !GROUPS.iter().any(|g| g.0 == self.group)
            || !SORTS.iter().any(|s| s.0 == self.sort)
            || !(0..=if self.group == "music" {
                i64::MAX - MORE
            } else {
                100_000
            })
                .contains(&self.offset)
            || !(1..=MORE).contains(&self.limit())
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// Where the browser fetches the next tiles of this listing.
    fn more(&self) -> String {
        let mut uri = reqwest::Url::parse("http://localhost/catalog/tiles").expect("fixed URL");
        for (k, v) in [
            ("group", self.group.as_str()),
            ("q", &self.q),
            ("provider", &self.provider),
            ("genre", &self.genre),
            ("sort", &self.sort),
        ] {
            if !v.is_empty() {
                uri.query_pairs_mut().append_pair(k, v);
            }
        }
        uri.as_str()["http://localhost".len()..].to_owned()
    }
    fn default_sort(group: &str) -> &'static str {
        if group == "music" {
            "newest"
        } else {
            "category"
        }
    }

    fn url(&self, group: &str, sort: &str, offset: i64) -> String {
        let mut uri = reqwest::Url::parse("http://localhost/catalog").expect("fixed URL");
        for (k, v) in [
            ("group", group),
            ("q", &self.q),
            ("provider", &self.provider),
            ("genre", &self.genre),
            (
                "sort",
                if sort == Self::default_sort(group) {
                    ""
                } else {
                    sort
                },
            ),
        ] {
            if !v.is_empty() {
                uri.query_pairs_mut().append_pair(k, v);
            }
        }
        if offset > 0 {
            uri.query_pairs_mut()
                .append_pair("offset", &offset.to_string());
        }
        esc(&uri.as_str()["http://localhost".len()..])
    }
}
const PAGE: i64 = 24;
/// The most tiles one request for more may ask for.
const MORE: i64 = 96;
/// Long lists send this many tiles with the page and fetch the rest.
const FIRST: i64 = 48;

/// A shelf of tiles. When it holds fewer than `total`, `more` is where the
/// browser fetches the rest, in blocks, as the viewer scrolls.
fn shelf(group: &str, rows: &[data::Tile], total: i64, more: Option<&str>) -> String {
    let mut out = format!(r#"<ul class="shelf" data-group="{group}""#);
    if let Some(url) = more.filter(|_| total > rows.len() as i64) {
        write!(out, r#" data-total="{total}" data-more="{}""#, esc(url)).unwrap();
    }
    out.push('>');
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&tile(row, i >= 10, group));
    }
    out + "</ul>"
}

/// The part of a list the browser asks for next.
#[derive(Deserialize)]
struct Slice {
    #[serde(default)]
    section: String,
    offset: i64,
    limit: i64,
}

impl Slice {
    fn check(&self) -> Result<(), ApiError> {
        if (0..=100_000).contains(&self.offset) && (1..=MORE).contains(&self.limit) {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

/// More tiles for a shelf, as bare list items.
fn fragment(rows: &[data::Tile], group: &str) -> Html<String> {
    Html(rows.iter().map(|row| tile(row, true, group)).collect())
}

/// The catalogue's next tiles, for the same filters as the page.
async fn more(
    State(pool): State<PgPool>,
    Query(mut filter): Query<Filters>,
) -> Result<Html<String>, ApiError> {
    filter.check()?;
    let rows = data::tiles(&pool, &filter, true)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(fragment(&rows, &filter.group))
}
const SORTS: [(&str, &str); 4] = [
    ("category", "Media type"),
    ("title", "Title A–Z"),
    ("newest", "Newest first"),
    ("oldest", "Oldest first"),
];

fn spotlight(rows: &[data::Tile]) -> String {
    let mut featured: Vec<_> = rows
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "movie" | "anime" | "tv" | "artist"))
        .filter_map(|r| backdrop(&r.art).map(|img| (r, img)))
        .collect();
    featured.sort_by_key(|(r, _)| std::cmp::Reverse(r.popularity() as i64));
    let mut seen = std::collections::BTreeSet::new();
    let (mut picks, extra): (Vec<_>, Vec<_>) = featured
        .into_iter()
        .partition(|(r, _)| seen.insert(&r.kind));
    picks.extend(extra);
    picks.truncate(5);
    if picks.is_empty() {
        return String::new();
    }
    // The ambient image follows the visible slide.
    let mut html = ambient(Some(picks[0].1.as_str()));
    html.push_str(
        r#"<section class="spotlight" aria-label="Featured titles" aria-roledescription="carousel">"#,
    );
    let mut steps = String::new();
    for (i, (row, img)) in picks.iter().enumerate() {
        let mut info = vec![];
        if let Some(r) = score(&row.ratings) {
            info.push(score_html(r))
        }
        if let Some(y) = &row.year {
            info.push(esc(y))
        }
        if let Some(text) = row.summary() {
            info.push(esc(&text))
        }
        info.extend(row.genres.iter().take(2).map(|g| esc(g)));
        let name = esc(&row.title);
        let heading = gallery::heading(&row.title, &row.kind, "en-US", &row.art, i != 0);
        let source = if i == 0 {
            "fetchpriority=\"high\" src"
        } else {
            "loading=\"lazy\" src"
        };
        let hidden = if i == 0 { "" } else { "hidden" };
        write!(
            html,
            r#"<article class="slide" {hidden} aria-label="{name}">
           <img class="scene" {source}="{}" alt="">
           <div class="slide-body"><h2>{heading}</h2><div class="byline">{}</div><p>{}</p>
           <a class="action" href="{}">View details{}</a></div>
        </article>"#,
            esc(img),
            info.join("<i></i>"),
            esc(row.overview.as_deref().unwrap_or_default()),
            row.href(),
            icon("go")
        )
        .unwrap();
        write!(
            steps,
            r#"<button aria-label="Show {name}" aria-pressed="{}" data-offset="{i}"></button>"#,
            i == 0
        )
        .unwrap();
    }
    if picks.len() > 1 {
        write!(html,r#"<div class="slides-nav js-only">{steps}<button class="prev" aria-label="Previous title">{}</button><button class="next" aria-label="Next title">{}</button></div>"#,icon("left"),icon("right")).unwrap();
    }
    html + "</section>"
}

/// One catalogue tile. Studio and network pages reuse it.
fn tile(row: &data::Tile, lazy: bool, group: &str) -> String {
    let date = match row.summary.as_deref() {
        _ if group == "music" && row.kind == "artist" && row.sort_date.is_some() => {
            format!(
                " · Latest {}",
                esc(row.sort_date.as_deref().unwrap_or_default())
            )
        }
        _ if row.kind == "artist" && (row.summary.is_some()) => row
            .summary()
            .map(|s| format!(" · {}", esc(&s)))
            .unwrap_or_default(),
        None if row.kind == "artist" && row.providers == 0 => " · Credit only".to_owned(),
        _ => row
            .year
            .as_ref()
            .map(|y| format!(" · {}", esc(y)))
            .unwrap_or_default(),
    };
    let rating = score(&row.ratings).map(score_html).unwrap_or_default();
    let sources = if row.providers == 0 && row.kind == "collection" {
        String::from("From films")
    } else if row.providers == 0 {
        String::from("Credit only")
    } else {
        plural(row.providers, "source")
    };
    let image = match cover(&row.art) {
        None if row.kind == "artist" => artist_sleeve(row, lazy),
        cover => poster(cover.as_deref(), &row.kind, lazy),
    };
    let extra = if row.kind == "artist" {
        row.year.clone().unwrap_or_default()
    } else {
        row.summary().unwrap_or_default()
    };
    format!(
        r#"<li><a class="tile" href="{}">{image}<span class="tile-text"><span class="caption">{}</span><span class="meta">{}{date}</span></span><span class="extra">{}</span><span class="score">{rating}</span><span class="source-count">{}{sources}</span></a></li>"#,
        row.href(),
        esc(&row.title),
        label(&row.kind),
        esc(&extra),
        icon("layers")
    )
}

/// What the providers know beyond the saved catalogue. A search asks them, and
/// what they find is saved and listed here. Crawlers and visitors over their
/// allowance see only what is saved.
async fn beyond(
    pool: &PgPool,
    filter: &Filters,
    rows: &[data::Tile],
    may_ask: bool,
) -> Result<String, ApiError> {
    use catalog::found::{self, Ask, Progress};
    let kinds: &[&str] = match filter.group.as_str() {
        "" => &["movie", "tv", "person"],
        "movies" => &["movie"],
        "tv" => &["tv"],
        "anime" => &["anime"],
        "people" => &["person"],
        "music" => &["artist"],
        _ => return Ok(String::new()),
    };
    let name = catalog::lookup::name_key(&filter.q);
    if name.chars().count() < 2 {
        return Ok(String::new());
    }
    // A film can share its name with a saved artist. Judge each kind by itself.
    let missing: Vec<&str> = kinds
        .iter()
        .copied()
        .filter(|kind| {
            !rows
                .iter()
                .any(|row| row.kind == *kind && catalog::lookup::name_key(&row.title) == name)
        })
        .collect();
    if !may_ask || missing.is_empty() {
        return Ok(String::new());
    }
    let ask = Ask {
        query: &filter.q,
        kinds: &missing,
        year: None,
        language: "en-US",
    };
    let progress = found::outside(pool, crate::movies::Ticket::Internal, &ask, Duration::ZERO)
        .await
        .map_err(ApiError::unavailable)?;
    changing();
    let ids: Vec<i32> = data::found(pool, &filter.q, &missing, 12)
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .flatten()
        .collect();
    let hits = data::load(pool, &ids, 0)
        .await
        .map_err(ApiError::unavailable)?;
    let mut out = String::new();
    let new: Vec<_> = hits
        .iter()
        .filter(|hit| !rows.iter().any(|row| row.id == hit.id))
        .take(24)
        .collect();
    if !new.is_empty() {
        out.push_str(r#"<section class="credits"><h2>More results</h2><ul>"#);
        for hit in new {
            write!(
                out,
                r#"<li><a href="{}" rel="nofollow">{}</a> <span class="muted">{}{}</span></li>"#,
                hit.href(),
                esc(&hit.title),
                label(&hit.kind),
                hit.year
                    .as_deref()
                    .map(|year| format!(" · {}", esc(year)))
                    .unwrap_or_default(),
            )
            .unwrap();
        }
        out.push_str("</ul></section>");
    }
    match progress {
        Progress::Complete => {}
        Progress::Running => out.push_str(
            r#"<p class="muted" role="status">Still searching. Search again in a moment for more results.</p>"#,
        ),
        Progress::Unavailable => out.push_str(
            r#"<p class="muted" role="status">Some sources did not answer. Try again later.</p>"#,
        ),
    }
    Ok(out)
}

/// The groups of a search over everything: the kind, its heading, the shelf's
/// shape and the tab that lists more.
const SEARCHED: [(&str, &str, &str, &str); 8] = [
    ("movie", "Movies", "movies", "movies"),
    ("tv", "TV Shows", "tv", "tv"),
    ("anime", "Anime", "anime", "anime"),
    ("person", "People", "people", "people"),
    ("artist", "Artists", "music", "music"),
    ("release_group", "Albums", "music", ""),
    ("recording", "Songs", "music", ""),
    ("book", "Books", "books", "books"),
];
const SEARCHED_EACH: i64 = 12;

/// The best matches of each group, searched at the same time.
/// The music tab has three kinds of its own, so it shows more of each.
async fn searched(
    pool: &PgPool,
    query: &str,
    music: bool,
) -> Result<(Vec<data::Tile>, Vec<usize>), ApiError> {
    let wanted = |group: &(&str, &str, &str, &str)| !music || group.2 == "music";
    let kinds: Vec<&str> = SEARCHED.iter().filter(|g| wanted(g)).map(|g| g.0).collect();
    let each = if music { 48 } else { SEARCHED_EACH };
    let mut hits = data::found(pool, query, &kinds, each)
        .await
        .map_err(ApiError::unavailable)?
        .into_iter();
    let found: Vec<Vec<i32>> = SEARCHED
        .iter()
        .map(|group| {
            if wanted(group) {
                hits.next().unwrap_or_default()
            } else {
                Vec::new()
            }
        })
        .collect();
    let ids: Vec<i32> = found.iter().flatten().copied().collect();
    let mut rows = data::load(pool, &ids, ids.len() as i64)
        .await
        .map_err(ApiError::unavailable)?;
    data::fill_artists(pool, &mut rows).await;
    Ok((rows, found.iter().map(Vec::len).collect()))
}

async fn index(
    State(pool): State<PgPool>,
    Query(mut filter): Query<Filters>,
    req: Request,
) -> Result<Html<String>, ApiError> {
    filter.check()?;
    filter.limit = PAGE;
    // A search over everything shows each kind apart.
    let grouped = !filter.q.is_empty()
        && matches!(filter.group.as_str(), "" | "music")
        && filter.genre.is_empty()
        && filter.provider.is_empty();
    let ((rows, sizes), strip) = tokio::try_join!(
        async {
            if grouped {
                return searched(&pool, &filter.q, filter.group == "music").await;
            }
            data::tiles(&pool, &filter, true)
                .await
                .map(|rows| (rows, Vec::new()))
                .map_err(ApiError::unavailable)
        },
        companies::strip(
            &pool,
            if matches!(filter.group.as_str(), "movies" | "tv" | "anime") {
                &filter.q
            } else {
                ""
            }
        ),
    )?;
    let total = rows.first().map_or(0, |r| r.total);
    let searching = !filter.q.is_empty();
    if searching {
        noindex();
    }
    let mut out = String::new();
    let heading = if searching {
        format!("Results for “{}”", esc(&filter.q))
    } else if !filter.genre.is_empty() {
        // Name the genre the way the titles themselves spell it.
        let key = filter.genre.to_lowercase();
        let name = rows
            .iter()
            .flat_map(|r| &r.genres)
            .find(|g| g.to_lowercase() == key)
            .unwrap_or(&filter.genre);
        esc(name)
    } else if !filter.provider.is_empty() {
        esc(ui::provider(&filter.provider))
    } else if !filter.group.is_empty() {
        group_name(&filter.group).to_owned()
    } else {
        if filter.offset == 0 && filter.sort == "category" {
            out.push_str(&spotlight(&rows));
        }
        "Catalogue".into()
    };
    write!(
        out,
        r#"<div class="catalogue" id="catalogue"><div class="title-row"><h1>{heading}</h1>"#
    )
    .unwrap();
    write!(out, r#"<span class="total">{total}</span>"#).unwrap();
    if !filter.genre.is_empty() {
        write!(
            out,
            r#"<span class="genre-tag">{}Genre</span>"#,
            icon("tag")
        )
        .unwrap();
    }
    if searching || !filter.provider.is_empty() || !filter.genre.is_empty() {
        write!(
            out,
            r#"<a class="reset" href="/catalog">{}Clear</a>"#,
            icon("close")
        )
        .unwrap();
    }
    out.push_str(r#"</div><div class="toolbar"><nav class="tabs" aria-label="Media type">"#);
    let tab_sort = if filter.sort == Filters::default_sort(&filter.group) {
        ""
    } else {
        &filter.sort
    };
    for (key, name, glyph) in GROUPS {
        write!(
            out,
            r#"<a href="{}"{}>{}{name}</a>"#,
            filter.url(key, tab_sort, 0),
            active(key == filter.group),
            icon(glyph)
        )
        .unwrap();
    }
    out.push_str(
        r#"</nav><div class="tools"><details class="sort"><summary aria-label="Sort catalogue">"#,
    );
    out.push_str(&icon("sort"));
    out.push_str(SORTS.iter().find(|s| s.0 == filter.sort).unwrap().1);
    out.push_str(&icon("down"));
    out.push_str("</summary><div>");
    for (key, name) in SORTS {
        write!(
            out,
            r#"<a href="{}"{}>{name}</a>"#,
            filter.url(&filter.group, key, 0),
            active(filter.sort == key)
        )
        .unwrap();
    }
    write!(out,r#"</div></details><div role="group" aria-label="Catalogue layout" class="view-switch js-only"><button aria-label="Grid view" aria-pressed="true" data-view="grid">{}</button><button aria-label="List view" aria-pressed="false" data-view="list">{}</button></div></div></div>"#,icon("grid"),icon("list")).unwrap();
    // Matching studios and networks come first. A search that finds only
    // those is not empty.
    out.push_str(&strip);
    let more_found =
        if searching && filter.offset == 0 && filter.genre.is_empty() && filter.provider.is_empty()
        {
            let agent = req
                .headers()
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            let may_ask =
                operator() || !limits::crawler(agent) && limits::allow(&visitor(&req), "search");
            beyond(&pool, &filter, &rows, may_ask).await?
        } else {
            String::new()
        };
    if rows.is_empty() && strip.is_empty() && more_found.is_empty() {
        write!(out,r#"<div class="empty">{}<h2>No records found</h2><a href="/catalog">Browse the catalogue</a></div>"#,icon("search")).unwrap();
    }
    // From the first page the browser fills in the rest as it scrolls. The
    // page links remain for browsers without scripts and later pages.
    // The browser's scroll placeholders cannot represent millions of tiles.
    let more = (filter.offset == 0 && !grouped && total <= 10_000).then(|| filter.more());
    if grouped {
        let mut rest = rows.as_slice();
        for ((_, name, shape, tab), size) in SEARCHED.into_iter().zip(sizes) {
            let (these, others) = rest.split_at(size.min(rest.len()));
            rest = others;
            if these.is_empty() {
                continue;
            }
            let title = if tab.is_empty() {
                name.to_owned()
            } else {
                format!(r#"<a href="{}">{name}</a>"#, filter.url(tab, "category", 0))
            };
            write!(
                out,
                r#"<section class="company-group"><div class="title-row"><h2>{title} <small>{}</small></h2></div>{}</section>"#,
                these.len(),
                shelf(shape, these, these.len() as i64, None)
            )
            .unwrap();
        }
    } else if !rows.is_empty() {
        out.push_str(&shelf(&filter.group, &rows, total, more.as_deref()));
    }
    if !grouped && (filter.offset > 0 || filter.offset + PAGE < total) {
        out.push_str(if more.is_some() {
            r#"<nav class="paging virtual" aria-label="Pages">"#
        } else {
            r#"<nav class="paging" aria-label="Pages">"#
        });
        for (n, title) in [
            (filter.offset - PAGE, "Previous"),
            (filter.offset + PAGE, "Next"),
        ] {
            if n >= 0 && (title == "Previous" || n < total) {
                write!(
                    out,
                    r#"<a href="{}">{title}</a>"#,
                    filter.url(&filter.group, &filter.sort, n)
                )
                .unwrap();
            }
        }
        out.push_str("</nav>");
    }
    out.push_str(&more_found);
    out.push_str("</div>");
    let area = if filter.provider.is_empty() {
        "catalog"
    } else {
        "providers"
    };
    let name = if filter.group.is_empty() {
        "Catalogue"
    } else {
        group_name(&filter.group)
    };
    // Sort orders and searches are views of the plain listing, so its address
    // is the one search engines keep.
    let path = Filters {
        provider: filter.provider.clone(),
        genre: filter.genre.clone(),
        ..Filters::default()
    }
    .url(&filter.group, "", filter.offset)
    .replace("&amp;", "&");
    let items: Vec<_> = rows.iter().map(|t| (t.title.clone(), t.href())).collect();
    let card = ui::Card {
        data: Some(schema::list(name, &path, &items)),
        ..ui::Card::plain(
            path.clone(),
            name,
            format!(
                "{} in the Heya catalogue: {}, with details merged from TMDB, TheTVDB, AniDB, MusicBrainz and more.",
                name,
                plural(total, "title")
            ),
        )
    };
    Ok(ui::page_with_card(
        name,
        area,
        &filter.q,
        "",
        Some(&card),
        out,
    ))
}

async fn providers(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    // The planner's counts: counting the rows would take longer than a page may.
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "WITH share AS (
           SELECT s.tablename,v.provider,(v.share*greatest(c.reltuples,0))::bigint AS n
           FROM pg_stats s
           JOIN pg_class c ON c.oid=('heya.'||s.tablename)::regclass
           CROSS JOIN LATERAL unnest(s.most_common_vals::text::text[],s.most_common_freqs)
             AS v(provider,share)
           WHERE s.schemaname='heya' AND s.attname='provider'
             AND s.tablename IN ('external_ids','sources')
         )
         SELECT p.provider,
           coalesce(max(n) FILTER (WHERE tablename='external_ids'),0),
           coalesce(max(n) FILTER (WHERE tablename='sources'),0)
         FROM providers p JOIN share USING (provider)
         GROUP BY p.provider ORDER BY p.provider",
    )
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    let most = rows.iter().map(|r| r.1).max().unwrap_or(1).max(1);
    let mut out = format!(
        r#"<div class="page-title"><h1>Providers</h1><span class="total">{}</span></div><p class="lead">Browse published records by their contributing source.</p><div class="provider-grid">"#,
        rows.len()
    );
    for (p, n, observations) in rows {
        let f = Filters {
            provider: p.clone(),
            ..Default::default()
        };
        // The bar compares each provider's reach with the widest one.
        let share = (n * 100 / most).max(2);
        write!(
            out,
            r#"<a class="provider-card" data-provider="{}" href="{}">{}<span class="provider-name"><b>{}</b><small>{}</small></span>{}<span class="provider-stats"><strong>{n}</strong> {} · {}</span><svg class="share" viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true"><rect width="100" height="4" rx="2"/><rect width="{share}" height="4" rx="2"/></svg></a>"#,
            esc(&p),
            f.url("", "category", 0),
            ui::mark(&p),
            esc(ui::provider(&p)),
            ui::role(&p),
            icon("right"),
            if n == 1 { "record" } else { "records" },
            plural(observations, "contribution")
        )
        .unwrap();
    }
    out.push_str("</div>");
    let card = ui::Card::plain(
        "/providers",
        "Metadata providers",
        "The sources behind the Heya catalogue and how much each one contributes.",
    );
    Ok(ui::page_with_card(
        "Providers",
        "providers",
        "",
        "",
        Some(&card),
        out,
    ))
}
