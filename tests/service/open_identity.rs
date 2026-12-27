//! Reads are open to everybody. An installation makes its identity itself.

use reqwest::{Method, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

const ADA: &str = "00000000-0000-4000-8000-0000000000a1";
const BEA: &str = "00000000-0000-4000-8000-0000000000a2";

fn identity(digit: char) -> String {
    format!("open_{}", digit.to_string().repeat(64))
}

fn film(id: usize) -> Value {
    json!({"key": Uuid::new_v4(), "evidence": {"kind":"movie","ids":{"tmdb": id.to_string()}}})
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn reads_are_open_and_an_installation_names_itself() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let given = service.cli(&["client", "add", "own"]).await;
    let given = given.trim();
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
        for token in [None, Some("heya_made_up"), Some(given)] {
            let (status, keep, body) = ask(Method::GET, &path, token, None).await;
            assert_eq!(status, 200, "{path}: {body}");
            assert!(keep.starts_with("public, max-age=300"), "{path}: {keep}");
        }
    }
    // Nothing has filled the lists here, so no cache may hold them yet.
    for path in ["/v1/charts", "/v1/charts/movies/trending"] {
        for token in [None, Some("heya_made_up"), Some(given)] {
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

    // What belongs to one installation needs to know which it is.
    for token in [None, Some("heya_made_up"), Some("open_short")] {
        for path in ["/v1/limits", "/v1/completions"] {
            assert_eq!(ask(Method::GET, path, token, None).await.0, 401, "{path}");
        }
        let receipts = json!({"receipts":[ADA]});
        for (path, body) in [("/v1/lookups", film(1)), ("/v1/exchange", receipts)] {
            assert_eq!(
                ask(Method::POST, path, token, Some(body)).await.0,
                401,
                "{path}"
            );
        }
    }
    assert_eq!(db.sql("SELECT count(*) FROM clients").await.trim(), "1");

    // A new installation is known from its first lookup, and only by that.
    let (one, two) = (identity('a'), identity('b'));
    let (status, keep, body) = ask(Method::POST, "/v1/lookups", Some(&one), Some(film(603))).await;
    assert_eq!(
        (status, keep.as_str()),
        (202, "private, no-store"),
        "{body}"
    );
    let receipt: Value = serde_json::from_str(&body).unwrap();
    let path = format!("/v1/lookups/{}", receipt["request_id"].as_str().unwrap());
    assert_eq!(ask(Method::GET, &path, Some(&one), None).await.0, 200);
    for other in [two.as_str(), given] {
        assert_eq!(ask(Method::GET, &path, Some(other), None).await.0, 404);
    }
    let known = db
        .sql("SELECT count(*) FROM clients WHERE open AND name ~ '^open [0-9a-f]{32}$'")
        .await;
    assert_eq!(known.trim(), "2");

    // However much strangers have waiting, the given token has its places.
    for id in 1..=20 {
        ask(Method::POST, "/v1/lookups", Some(&one), Some(film(id))).await;
    }
    db.sql(
        "INSERT INTO lookups(client_id,kind,checksum,state)
         SELECT c.id,'movie','','pending' FROM clients c,generate_series(1,600)
         WHERE c.id=(SELECT client_id FROM lookups LIMIT 1)",
    )
    .await;
    let own = ask(Method::POST, "/v1/lookups", Some(given), Some(film(41))).await;
    assert_eq!(own.0, 202, "{}", own.2);
    let few = ask(Method::POST, "/v1/lookups", Some(&two), Some(film(42))).await;
    assert_eq!(few.0, 202, "{}", few.2);
    let full = ask(Method::POST, "/v1/lookups", Some(&one), Some(film(43))).await;
    assert_eq!(full.0, 429, "{}", full.2);
    db.sql("DELETE FROM lookups WHERE checksum=''").await;

    // The provider is asked for everybody in turn.
    for id in [41, 42] {
        stub.reply(id, 200, json!({"title": format!("Film {id}")}));
    }
    let worker = service.start("worker").await;
    eventually("the two others", async || {
        (stub.calls(41, "en-US") >= 1 && stub.calls(42, "en-US") >= 1).then_some(())
    })
    .await;
    let before = (1..=20).filter(|id| stub.calls(*id, "en-US") > 0).count();
    assert!(before < 12, "{before} of the long queue went first");
    worker.stop().await;
    running.stop().await;
}
