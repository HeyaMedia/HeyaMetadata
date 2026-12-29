//! Catalog reads remain open while receipts stay out of public caches.

use reqwest::{Method, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Postgres, Service};

const ADA: &str = "00000000-0000-4000-8000-0000000000a1";
const BEA: &str = "00000000-0000-4000-8000-0000000000a2";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn public_reads_and_private_receipts_need_no_registration() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES ('{ADA}','artist','Ada'),('{BEA}','artist','Bea');
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;"
    ))
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let ask = async |method: Method, path: &str, token: Option<&str>, body: Option<Value>| {
        let request = api
            .request(method, path, token)
            .header("x-forwarded-for", "203.0.113.9");
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            None => request,
        };
        let answer = request.send().await.unwrap();
        let keep = answer.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_owned();
        (answer.status().as_u16(), keep, answer.text().await.unwrap())
    };

    // Reads need nothing, and caches may hold them. A made-up token is no harm.
    for path in [
        format!("/v1/catalog/{ADA}"),
        format!("/v1/catalog/{ADA}/links"),
        "/v1/search?q=Ada&saved=true".into(),
        "/v1/genres".into(),
        "/v1/studios".into(),
        "/v1/viewing-orders".into(),
    ] {
        for token in [None, Some("ignored")] {
            let (status, keep, body) = ask(Method::GET, &path, token, None).await;
            assert_eq!(status, 200, "{path}: {body}");
            assert!(keep.starts_with("public, max-age=300"), "{path}: {keep}");
        }
    }
    // Nothing has filled the lists here, so no cache may hold them yet.
    for path in ["/v1/charts", "/v1/charts/movies/trending"] {
        for token in [None, Some("ignored")] {
            let (status, keep, body) = ask(Method::GET, path, token, None).await;
            assert_eq!((status, keep.as_str()), (200, "no-store"), "{path}: {body}");
        }
    }
    let unknown = format!("/v1/catalog/{}", Uuid::new_v4());
    let (status, keep, _) = ask(Method::GET, &unknown, None, None).await;
    assert_eq!((status, keep.as_str()), (404, "public, max-age=60"));
    for path in ["/v1/changes", "/v1/providers/stopped"] {
        let (status, keep, _) = ask(Method::GET, path, None, None).await;
        assert_eq!(
            (status, keep.as_str()),
            (200, "private, no-store"),
            "{path}"
        );
    }
    let records = json!({"records":[{"id":ADA}]});
    let (status, _, body) = ask(Method::POST, "/v1/exchange", None, Some(records)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        api.get("/v1/completions", 404).await.headers[header::CACHE_CONTROL],
        "private, no-store"
    );
    running.stop().await;
}
