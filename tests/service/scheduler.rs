use reqwest::{Method, header};
use serde_json::json;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn refresh_takes_a_share_of_each_provider_that_is_on() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb,tvdb,tvmaze".into()),
    ]);
    service.cli(&["migrate"]).await;
    for task in ["cleanup", "anime_collections", "viewing_orders"] {
        service.cli(&["cron", "pause", task]).await;
    }
    // A worker that starts says which providers have credentials. Wait for that,
    // so that it does not undo what follows.
    db.sql("UPDATE providers SET blocked_until='infinity' WHERE provider='tmdb'")
        .await;
    let worker = service.start("worker").await;
    eventually("the worker has read its credentials", async || {
        (db.sql("SELECT blocked_until IS NULL FROM providers WHERE provider='tmdb'")
            .await
            == "t")
            .then_some(())
    })
    .await;
    // All three are pacing. tmdb starts once in 45 s, so its share of a run is
    // two. tvdb is paused and tvmaze has no credentials: both are off.
    db.sql(
        "UPDATE providers SET next_start_at=now()+interval '1 hour',
            interval_ms=CASE provider WHEN 'tmdb' THEN 45000 ELSE interval_ms END,
            paused=(provider='tvdb'),
            blocked_until=CASE provider WHEN 'tvmaze' THEN 'infinity'::timestamptz END
         WHERE provider IN ('tmdb','tvdb','tvmaze')",
    )
    .await;
    db.sql(
        "WITH film AS (
             INSERT INTO items(uuid,kind,title)
             SELECT gen_random_uuid(),'movie','Film '||n FROM generate_series(1,3) n
             RETURNING id
         ), wanted AS (
             SELECT p AS provider,id,id::text AS key FROM film,
                 unnest(ARRAY['tmdb','tvdb','tvmaze']) p
         ), named AS (
             INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'movie',provider,key FROM wanted
         )
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
         SELECT id,provider,'movie',key,'ready',now()-interval '31 days' FROM wanted",
    )
    .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("refresh", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='refresh'")
            .await
            == "completed")
            .then_some(())
    })
    .await;
    assert_eq!(
        db.sql(
            "SELECT string_agg(provider||' '||state||' '||n, ', ' ORDER BY provider,state)
             FROM (SELECT provider,state,count(*) n FROM sources GROUP BY 1,2) s",
        )
        .await,
        "tmdb ready 1, tmdb waiting 2, tvdb ready 3, tvmaze ready 3"
    );
    // In the ordinary line: a request goes before it.
    assert_eq!(
        db.sql("SELECT count(*) FROM sources WHERE state='waiting' AND retry_at>'-infinity'")
            .await,
        "2"
    );
    worker.stop().await;
}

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
    eventually("every section of the film is answered", async || {
        (db.sql("SELECT count(*) FROM sources WHERE state IN ('ready','missing')")
            .await
            == "3")
            .then_some(())
    })
    .await;
    fixture.reply(77, 200, json!({"title": "New"}));
    db.sql("UPDATE sources SET checked_at=now()-interval '31 days'")
        .await;
    // A provider that is pacing requests does not keep a refresh out of the queue.
    db.sql("UPDATE providers SET next_start_at=now()+interval '3 seconds' WHERE provider='tmdb'")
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
