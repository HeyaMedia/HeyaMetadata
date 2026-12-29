//! What a media server is told when it asks too much, or when a provider is
//! paused or refuses for a while.

use reqwest::{Method, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

fn film(id: usize) -> Value {
    json!({"key": Uuid::new_v4(), "evidence": {"kind":"movie","ids":{"tmdb": id.to_string()}}})
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_full_queue_and_a_paused_or_busy_provider() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let ask = |address: &str, body: &Value| {
        api.request(Method::POST, "/v1/lookups", None)
            .header("x-forwarded-for", address)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
    };

    // No worker runs, so every lookup stays open.
    let limit = api.get("/v1/limits", 200).await.json()["queue_limit"]
        .as_u64()
        .unwrap() as usize;
    for id in 1..=limit {
        api.send(ask("2001:db8::1", &film(id)), 202).await;
    }
    let refused = api.send(ask("2001:db8::abcd", &film(limit + 1)), 429).await;
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
    assert_eq!(refused.json()["code"], "queue_full");
    // A different IPv6 /64 has its own queue.
    api.send(ask("2001:db8:0:1::1", &film(limit + 2)), 202)
        .await;

    service.cli(&["provider", "pause"]).await;
    let paused = api
        .send(ask("2001:db8:0:1::1", &film(limit + 3)), 503)
        .await;
    assert_eq!(paused.json()["code"], "provider_paused");
    let stopped = api.get("/v1/providers/stopped", 200).await.json();
    assert!(stopped.to_string().contains("tmdb"), "{stopped}");
    service.cli(&["provider", "resume"]).await;

    // A provider that says to come back later is asked again, not given up on.
    db.sql("DELETE FROM lookups; DELETE FROM sources; DELETE FROM river_job;")
        .await;
    stub.reply(900, 429, json!({}));
    let waiting = api
        .send(ask("2001:db8:0:1::1", &film(900)), 202)
        .await
        .json();
    let worker = service.start("worker").await;
    eventually("the refused request", async || {
        (stub.calls(900, "en-US") >= 1).then_some(())
    })
    .await;
    stub.reply(900, 200, json!({"title":"After the wait"}));
    let path = format!("/v1/lookups/{}", waiting["request_id"].as_str().unwrap());
    let done = eventually("the lookup after the wait", async || {
        let answer = api.get(&path, 200).await.json();
        (answer["state"] != "pending").then_some(answer)
    })
    .await;
    assert_eq!(done["state"], "ready", "{done}");
    assert!(stub.calls(900, "en-US") >= 2);
    worker.stop().await;
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_separate_worker_takes_turns_across_addresses() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    for id in 1..=16 {
        stub.reply(id, 200, json!({"title":format!("Film {id}")}));
        let address = if id == 16 { "192.0.2.2" } else { "192.0.2.1" };
        let ask = api
            .request(Method::POST, "/v1/lookups", None)
            .header("x-forwarded-for", address)
            .header(header::CONTENT_TYPE, "application/json")
            .body(film(id as usize).to_string());
        api.send(ask, 202).await;
    }
    let worker = service.start("worker").await;
    eventually("the small queue", async || {
        (stub.calls(16, "en-US") > 0).then_some(())
    })
    .await;
    let before = (1..16).filter(|id| stub.calls(*id, "en-US") > 0).count();
    assert!(before < 10, "{before} of the long queue went first");
    worker.stop().await;
    running.stop().await;
}
