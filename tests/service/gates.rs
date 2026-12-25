//! The gate of a provider holds for every request, and failures say why.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use serde_json::json;

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

const LISTENERS: &str = "/1/popularity/artist";

async fn prepared<'a>(pg: &'a Postgres, fixture: &Movies) -> (Database<'a>, Service) {
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    (db, service)
}

/// Two artists of one name, one of them a Last.fm page: their listeners are due.
async fn shared_name(db: &Database<'_>) {
    db.sql(
        "WITH a AS (
             INSERT INTO items(kind,title) SELECT 'artist','Nova' FROM generate_series(1,2)
             RETURNING id
         ), m AS (
             INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM a
         )
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
         SELECT min(id),'lastfm','artist','Nova','ready',now() FROM a",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn listener_counts_wait_for_the_gate_and_rest_when_told() {
    let pg = Postgres::start("256m").await;
    let fixture = Movies::start().await;
    fixture.request_route(LISTENERS, |_, _| {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("600"));
        (StatusCode::TOO_MANY_REQUESTS, headers, Json(json!({}))).into_response()
    });
    let (db, service) = prepared(&pg, &fixture).await;
    shared_name(&db).await;
    db.sql(
        "INSERT INTO providers(provider,interval_ms,slots,paused) VALUES('listenbrainz',1100,1,true)
         ON CONFLICT(provider) DO UPDATE SET paused=true",
    )
    .await;
    let worker = service.start("worker").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(fixture.count(LISTENERS), 0, "asked while paused");
    worker.stop().await;

    db.sql("UPDATE providers SET paused=false,next_start_at=now() WHERE provider='listenbrainz'")
        .await;
    let worker = service.start("worker").await;
    eventually("the rest that was asked for", async || {
        (db.sql(
            "SELECT next_start_at>now()+interval '500 seconds' AND reason='rate_limited'
             FROM providers WHERE provider='listenbrainz'",
        )
        .await
            == "t")
            .then_some(())
    })
    .await;
    assert_eq!(fixture.count(LISTENERS), 1);
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_refusal_by_listenbrainz_does_not_pause_it() {
    let pg = Postgres::start("256m").await;
    let fixture = Movies::start().await;
    fixture.route(
        "/similar-artists/json",
        StatusCode::FORBIDDEN,
        json!({}),
        HeaderMap::new(),
    );
    let (db, service) = prepared(&pg, &fixture).await;
    db.sql(
        "INSERT INTO sources(provider,section,key,state,retry_at) VALUES('listenbrainz','artist',
           '11111111-1111-4111-8111-111111111111/similar','waiting',now())",
    )
    .await;
    let worker = service.start("worker").await;
    eventually("the refusal", async || {
        (!db.sql("SELECT coalesce(error,'') FROM sources WHERE provider='listenbrainz'")
            .await
            .is_empty())
        .then_some(())
    })
    .await;
    assert_eq!(
        db.sql(
            "SELECT s.error||' '||p.paused FROM sources s JOIN providers p USING(provider)
             WHERE provider='listenbrainz'"
        )
        .await,
        "request_refused false"
    );
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_next_claim_keeps_its_gap_to_a_second_request() {
    const OLD: &str = "11111111-1111-4111-8111-111111111111";
    const NEW: &str = "22222222-2222-4222-8222-222222222222";
    const OTHER: &str = "33333333-3333-4333-8333-333333333333";
    let pg = Postgres::start("256m").await;
    let fixture = Movies::start().await;
    let asked: Arc<Mutex<Vec<(String, Instant)>>> = Default::default();
    for id in [OLD, NEW, OTHER] {
        let asked = asked.clone();
        fixture.request_route(&format!("/ws/2/artist/{id}"), move |_, _| {
            asked.lock().unwrap().push((id.into(), Instant::now()));
            if id == OLD {
                let location = format!("https://musicbrainz.org/ws/2/artist/{NEW}?fmt=json");
                (
                    StatusCode::MOVED_PERMANENTLY,
                    [(header::LOCATION, location)],
                )
                    .into_response()
            } else {
                Json(json!({"id": id, "name": "Nova"})).into_response()
            }
        });
    }
    let (db, service) = prepared(&pg, &fixture).await;
    db.sql(
        "INSERT INTO providers(provider,interval_ms,slots) VALUES('musicbrainz',2000,1)
         ON CONFLICT(provider) DO UPDATE SET interval_ms=2000,slots=1",
    )
    .await;
    db.sql(&format!(
        "INSERT INTO sources(provider,section,key,state,retry_at) VALUES
         ('musicbrainz','artist','{OLD}','waiting',now()-interval '1 minute'),
         ('musicbrainz','artist','{OTHER}','waiting',now())"
    ))
    .await;
    let worker = service.start("worker").await;
    eventually("all three requests", async || {
        (asked.lock().unwrap().len() >= 3).then_some(())
    })
    .await;
    {
        let asked = asked.lock().unwrap();
        let order: Vec<&str> = asked.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(order, [OLD, NEW, OTHER]);
        for pair in asked.windows(2) {
            let gap = pair[1].1 - pair[0].1;
            assert!(gap >= Duration::from_millis(1800), "gap {gap:?}");
        }
    }
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn failed_work_says_why_in_the_log() {
    let pg = Postgres::start("256m").await;
    let fixture = Movies::start().await;
    fixture.route(
        "/anime-list-mini.json",
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({}),
        HeaderMap::new(),
    );
    let (db, service) = prepared(&pg, &fixture).await;
    db.sql(
        "INSERT INTO sources(provider,section,key,state,retry_at)
         VALUES('anime_lists','anime','1','waiting',now())",
    )
    .await;
    let worker = service.start("worker").await;
    // A download of this kind is refused with fixtures, which names the cause.
    service.cli(&["cron", "run", "thexem_maps"]).await;
    eventually("both causes in the log", async || {
        let log = worker.log();
        (log.contains("fixture mode") && log.contains("could not read the anime lists"))
            .then_some(())
    })
    .await;
    worker.stop().await;
}
