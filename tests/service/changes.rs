//! How a media server follows what it has already bound: the change feed, the
//! documents, and records that were merged or retired.

use reqwest::Method;
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Api, Postgres, Service, eventually};

async fn changes(api: &Api, token: &str, query: &str) -> Value {
    api.authenticated(token, &format!("/v1/changes{query}"), 200)
        .await
}

/// The document that now holds a record. A media server that already has the
/// record sends its ETag, and then gets the newest.
async fn document(api: &Api, token: &str, record: Value) -> Value {
    let page = api
        .post(token, "/v1/exchange", &json!({"records":[record]}), 200)
        .await;
    assert_eq!(page["records"][0]["status"], 200, "{page}");
    page["records"][0]["document"].clone()
}

fn address(document: &Value) -> String {
    format!(
        "/v1/documents/{}/{}/{}",
        document["language"].as_str().unwrap(),
        document["id"].as_str().unwrap(),
        document["version"].as_str().unwrap()
    )
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn changes_documents_merges_and_retirements() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "follower"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    stub.reply(
        77,
        200,
        json!({"title":"First title","translations":{"translations":[
            {"iso_639_1":"da","iso_3166_1":"DK","data":{"title":"Dansk titel"}}]}}),
    );
    let first = api.discover(&token, "movie", "77").await;
    let second = api.discover(&token, "movie", "78").await;
    let danish = api
        .authenticated(&token, &format!("/v1/catalog/{first}?language=da-DK"), 200)
        .await;
    assert_eq!(danish["record"]["title"], "Dansk titel", "{danish}");

    // Read the whole feed one event at a time, as after a long absence.
    let mut page = changes(&api, &token, "?limit=1").await;
    let stream = page["stream_id"].as_str().unwrap().to_owned();
    let mut named = Vec::new();
    loop {
        let events = page["changes"].as_array().unwrap();
        assert!(events.len() <= 1, "{page}");
        named.extend(events.iter().map(|e| e["entity_id"].clone()));
        if page["next"] == page["head"] {
            break;
        }
        let after = page["next"].as_i64().unwrap();
        page = changes(
            &api,
            &token,
            &format!("?stream_id={stream}&after={after}&limit=1"),
        )
        .await;
    }
    assert!(named.contains(&json!(first)) && named.contains(&json!(second)));
    let since = |head: &Value| format!("?stream_id={stream}&after={head}");
    let head = page["head"].clone();
    assert_eq!(
        changes(&api, &token, &since(&head)).await["changes"],
        json!([])
    );

    // A document never changes at its address. New content has a new one.
    let old = document(&api, &token, json!({"id":first})).await;
    let held = api.get(&address(&old), 200).await;
    assert!(held.text().contains("First title"));
    let etag = held.json()["items"][0]["etag"].clone();
    assert!(etag.is_string(), "{}", held.text());
    stub.reply(77, 200, json!({"title":"Second title"}));
    db.sql("UPDATE sources SET checked_at=now()-interval '31 days'")
        .await;
    let receipt = api
        .post(
            &token,
            &format!("/v1/catalog/{first}/ensure"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(&token, &receipt).await;
    let events = eventually("the change to be published", async || {
        let page = changes(&api, &token, &since(&head)).await;
        (!page["changes"].as_array().unwrap().is_empty()).then_some(page)
    })
    .await;
    assert_eq!(events["changes"][0]["entity_id"], json!(first), "{events}");
    let new = document(&api, &token, json!({"id":first,"etag":etag})).await;
    assert_ne!(new["version"], old["version"]);
    assert!(
        api.get(&address(&new), 200)
            .await
            .text()
            .contains("Second title")
    );
    // Whoever still reads the old address gets the old bytes or is sent on.
    let still = api.get(&address(&old), 200).await;
    assert!(
        still.body == held.body || still.url.path() == address(&new),
        "{}",
        still.text()
    );
    // The fixed address of the record leads to the current version.
    let fixed = address(&new);
    let fixed = fixed.rsplit_once('/').unwrap().0;
    assert_eq!(api.get(fixed, 200).await.url.path(), address(&new));

    // A merged record leads to the one that took it over.
    let head = events["head"].clone();
    service
        .cli(&["catalog", "correct", "merge", &second, "--target", &first])
        .await;
    let redirected = api
        .send(
            api.request(Method::GET, &format!("/v1/catalog/{second}"), Some(&token)),
            200,
        )
        .await;
    assert_eq!(redirected.json()["record"]["id"], json!(first));
    let events = changes(&api, &token, &since(&head)).await;
    let redirect = events["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity_id"] == json!(second))
        .unwrap_or_else(|| panic!("{events}"));
    assert_eq!(redirect["action"], "redirect");
    assert_eq!(redirect["target"], json!(first));

    service.cli(&["catalog", "correct", "retire", &first]).await;
    api.send(
        api.request(Method::GET, &format!("/v1/catalog/{first}"), Some(&token)),
        410,
    )
    .await;
    worker.stop().await;
    running.stop().await;
}
