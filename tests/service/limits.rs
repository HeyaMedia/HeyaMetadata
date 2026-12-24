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
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "greedy"]).await;
    let other = service.cli(&["client", "add", "patient"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let ask = |token: &str, body: &Value| {
        api.request(Method::POST, "/v1/lookups", Some(token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
    };

    // No worker runs, so every lookup stays open.
    let limit = api.authenticated(&token, "/v1/limits", 200).await["queue_limit"]
        .as_u64()
        .unwrap() as usize;
    for id in 1..=limit {
        api.send(ask(&token, &film(id)), 202).await;
    }
    let refused = api.send(ask(&token, &film(limit + 1)), 429).await;
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
    assert_eq!(refused.json()["code"], "queue_full");
    // One installation's queue is not another's.
    api.send(ask(&other, &film(limit + 2)), 202).await;

    service.cli(&["provider", "pause"]).await;
    let paused = api.send(ask(&other, &film(limit + 3)), 503).await;
    assert_eq!(paused.json()["code"], "provider_paused");
    let stopped = api
        .authenticated(&other, "/v1/providers/stopped", 200)
        .await;
    assert!(stopped.to_string().contains("tmdb"), "{stopped}");
    service.cli(&["provider", "resume"]).await;

    // A provider that says to come back later is asked again, not given up on.
    db.sql("DELETE FROM lookups; DELETE FROM sources; DELETE FROM river_job;")
        .await;
    stub.reply(900, 429, json!({}));
    let waiting = api.send(ask(&other, &film(900)), 202).await.json();
    let worker = service.start("worker").await;
    eventually("the refused request", async || {
        (stub.calls(900, "en-US") >= 1).then_some(())
    })
    .await;
    stub.reply(900, 200, json!({"title":"After the wait"}));
    let path = format!("/v1/lookups/{}", waiting["request_id"].as_str().unwrap());
    let done = eventually("the lookup after the wait", async || {
        let answer = api.authenticated(&other, &path, 200).await;
        (answer["state"] != "pending").then_some(answer)
    })
    .await;
    assert_eq!(done["state"], "ready", "{done}");
    assert!(stub.calls(900, "en-US") >= 2);
    worker.stop().await;
    running.stop().await;
}
