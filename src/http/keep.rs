//! How long everybody may hold what the API gives to everybody. Most of these
//! answers then come from a cache near the caller and never reach the service.
use crate::musicbrainz::api::{HELD, Keep, WHOLE};
use axum::{
    body::{Body, to_bytes},
    http::{HeaderValue, Method, StatusCode, Uri, header},
    response::Response,
};

/// What is not known yet can be known a minute later.
const SOON: Keep = [
    ("cache-control", "public, max-age=60"),
    ("cdn-cache-control", "public, max-age=60"),
];

/// Reads whose answer changes only with the records that it names. It holds for
/// long and is flushed when one of them changes.
const RECORDS: [&str; 3] = [
    "/v1/catalog/{id}",
    "/v1/catalog/{id}/discography",
    "/v1/catalog/{id}/links",
];
/// Reads for everybody that hold for an hour.
const LISTS: [&str; 22] = [
    "/v1/charts",
    "/v1/charts/{group}/{list}",
    "/v1/charts/{group}/{part}/{id}",
    "/v1/catalog/{id}/recordings",
    "/v1/catalog/{id}/sources",
    "/v1/catalog/{id}/versions",
    "/v1/catalog/{id}/editions",
    "/v1/catalog/{id}/similar",
    "/v1/catalog/barcode/{code}",
    "/v1/search",
    "/v1/anime/titles",
    "/v1/studios",
    "/v1/studios/tmdb/{kind}/{id}",
    "/v1/genres",
    "/v1/genres/titles",
    "/v1/viewing-orders",
    "/v1/artists/{id}/memberships",
    "/v1/artists/{id}/move-proof",
    "/v1/artists/{id}/guests",
    "/v1/artists/{id}/videos",
    "/v1/artists/{id}/connections",
    "/v1/movies/tmdb/{id}",
];

/// Whether caches may hold an answer of this route at all.
pub(super) fn open(route: &str) -> bool {
    RECORDS.contains(&route) || LISTS.contains(&route)
}

/// Say how long the answer to an open read holds. False when it must not be
/// held: it is still being fetched, or something went wrong.
pub(super) async fn mark(
    route: &str,
    method: &Method,
    uri: &Uri,
    mut response: Response,
) -> (Response, bool) {
    if method != Method::GET && method != Method::HEAD || !open(route) {
        return (response, false);
    }
    let status = response.status();
    // A search that providers still work on.
    let whole = response
        .headers()
        .get("x-heya-search")
        .is_none_or(|state| state == "complete");
    let good = matches!(
        status,
        StatusCode::OK
            | StatusCode::NOT_MODIFIED
            | StatusCode::NOT_FOUND
            | StatusCode::GONE
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    );
    if !good || !whole {
        return (response, false);
    }
    if response.headers().contains_key(header::CACHE_CONTROL) {
        return (response, true);
    }
    let keep: Keep = match status {
        StatusCode::OK if method == Method::GET && RECORDS.contains(&route) => {
            let (parts, body) = response.into_parts();
            let Ok(body) = to_bytes(body, usize::MAX).await else {
                let mut failed = Response::new(Body::empty());
                *failed.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                return (failed, false);
            };
            let address = uri
                .path_and_query()
                .map(|at| super::public_address(at.as_str()));
            let held = match address {
                Some(address) => crate::edge::note(&address, &body, false).await,
                None => false,
            };
            response = Response::from_parts(parts, Body::from(body));
            if held { HELD } else { WHOLE }
        }
        StatusCode::OK | StatusCode::NOT_MODIFIED => WHOLE,
        _ => SOON,
    };
    for (name, value) in keep {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    (response, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    async fn said(route: &str, method: Method, response: impl IntoResponse) -> Option<String> {
        let uri = Uri::from_static("/v1/any");
        let (response, open) = mark(route, &method, &uri, response.into_response()).await;
        open.then(|| response.headers()["cache-control"].to_str().unwrap().into())
    }

    #[tokio::test]
    async fn only_finished_open_reads_are_held() {
        let get = || Method::GET;
        let genres = "/v1/genres";
        let whole = said(genres, get(), "[]").await.unwrap();
        assert!(whole.starts_with("public, max-age=300"));
        let missing = said("/v1/catalog/{id}", get(), StatusCode::NOT_FOUND).await;
        assert_eq!(missing.as_deref(), Some("public, max-age=60"));
        for status in [
            StatusCode::ACCEPTED,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(said(genres, get(), status).await.is_none(), "{status}");
        }
        let running = ([("x-heya-search", "running")], "[]");
        assert!(said("/v1/search", get(), running).await.is_none());
        assert!(said(genres, Method::POST, "[]").await.is_none());
        for route in [
            "/v1/lookups/{request_id}",
            "/v1/limits",
            "/v1/completions",
            "/v1/requests/{request_id}",
            "/v1/changes",
        ] {
            assert!(said(route, get(), "[]").await.is_none(), "{route}");
        }
    }
}
