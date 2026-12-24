use reqwest::{Method, header};
use serde_json::json;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn scheduler_roles_and_refresh() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb".into()),
    ]);
    service.cli(&["migrate"]).await;
    let list = service.json(&["cron", "list"]).await;
    let scheduled = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !row["next_run"].is_null())
        .map(|row| row["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        scheduled,
        ["anime_collections", "cleanup", "viewing_orders"]
    );
    // What follows is about one schedule. The other two are checked above.
    for task in ["anime_collections", "viewing_orders"] {
        service.cli(&["cron", "pause", task]).await;
    }
    service
        .cli_result(&["cron", "set", "refresh", "not a schedule"], false)
        .await;
    service.cli(&["cron", "set", "refresh", "1 4 * * *"]).await;
    service.cli(&["cron", "pause", "refresh"]).await;
    assert_eq!(
        db.sql("SELECT count(*) FROM tasks WHERE isfinite(next_run_at)")
            .await,
        "1"
    );
    let once = || service.cli(&["cron", "once"]);
    tokio::join!(once(), once(), once(), once());
    assert_eq!(db.sql("SELECT count(*) FROM task_runs").await, "1");
    service.cli_result(&["cron", "run", "cleanup"], false).await;
    db.sql("UPDATE tasks SET next_run_at=now()-interval '10 days' WHERE name='cleanup'")
        .await;
    let cron = service.start("cron").await;
    eventually("cron advances cleanup", async || {
        (db.sql("SELECT count(*) FROM tasks WHERE isfinite(next_run_at) AND next_run_at>now()")
            .await
            == "1")
            .then_some(())
    })
    .await;
    cron.stop().await;
    assert_eq!(db.sql("SELECT count(*) FROM task_runs").await, "1");
    assert_eq!(
        db.sql("SELECT state FROM river_job WHERE kind='maintenance'")
            .await,
        "available"
    );
    let worker = service.start("worker").await;
    eventually("cleanup completion", async || {
        (db.sql("SELECT outcome FROM task_runs").await == "completed").then_some(())
    })
    .await;
    service.cli(&["cron", "run", "musicbrainz_snapshot"]).await;
    eventually("snapshot failure", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='musicbrainz_snapshot'")
            .await
            == "failed")
            .then_some(())
    })
    .await;
    worker.stop().await;
    assert_eq!(
        service
            .json(&["cron", "history"])
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let token = service.cli(&["client", "add", "scheduler"]).await;
    service.settings.extend([
        ("HEYA_METADATA_CRON", "true".into()),
        ("HEYA_METADATA_WORKER", "true".into()),
    ]);
    service.cli(&["cron", "resume", "refresh"]).await;
    db.sql("UPDATE tasks SET next_run_at=now()-interval '1 day' WHERE name='cleanup'")
        .await;
    let server = service.start("serve").await;
    let api = server.api();
    assert!(
        api.get("/status", 200)
            .await
            .text()
            .contains("Scheduled work")
    );
    eventually("combined HTTP and cron cleanup", async || {
        (db.sql("SELECT count(*) FROM task_runs WHERE outcome='completed'")
            .await
            == "2")
            .then_some(())
    })
    .await;
    fixture.reply(77, 200, json!({"title": "Original"}));
    let discovery = api
        .send(
            api.request(Method::POST, "/v1/discoveries", Some(&token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"kind": "movie", "ids": {"tmdb": "77"}}).to_string()),
            202,
        )
        .await
        .json();
    assert_eq!(discovery["state"], "pending");
    let path = format!("/v1/requests/{}", discovery["request_id"].as_str().unwrap());
    eventually("fixture discovery", async || {
        let progress = api
            .send(api.request(Method::GET, &path, Some(&token)), 200)
            .await
            .json();
        match progress["state"].as_str().unwrap() {
            "running" | "queued" => None,
            "ready" => Some(()),
            _ => panic!("Unexpected discovery result: {progress}"),
        }
    })
    .await;
    assert_eq!(db.sql("SELECT count(*) FROM answers").await, "1");
    // The other sections of the film are still being asked, and refresh leaves a
    // provider alone while it is pacing requests.
    eventually("the provider is idle again", async || {
        (db.sql(
            "SELECT count(*) FROM sources WHERE state IN ('ready','missing')
                AND (SELECT next_start_at<=now() FROM providers WHERE provider='tmdb')",
        )
        .await
            == "3")
            .then_some(())
    })
    .await;
    fixture.reply(77, 200, json!({"title": "New"}));
    db.sql("UPDATE sources SET checked_at=now()-interval '31 days'")
        .await;
    db.sql("UPDATE providers SET next_start_at=now() WHERE provider='tmdb'")
        .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("scheduled refresh", async || {
        (db.sql("SELECT title FROM items WHERE kind='movie'").await == "New").then_some(())
    })
    .await;
    assert_eq!(
        db.sql("SELECT affected FROM task_runs WHERE name='refresh'")
            .await,
        "1"
    );
    assert_eq!(fixture.calls(77, "en-US"), 2);
    assert_eq!(
        api.get("/stats", 200).await.json()["schedules"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    server.stop().await;
}
