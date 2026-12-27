use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

/// Put searches in the queue, as the lookups of an import do.
async fn ask(db: &Database<'_>, names: &[&str]) {
    for name in names {
        db.sql(&format!(
            "INSERT INTO heya.sources(provider,section,key,state,retry_at)
             VALUES('deezer','artist','{name}','waiting',now())"
        ))
        .await;
    }
}

async fn state(db: &Database<'_>, name: &str) -> String {
    db.sql(&format!(
        "SELECT state||' '||coalesce(error,'-')||' '||attempts FROM heya.sources
         WHERE provider='deezer' AND section='artist' AND key='{name}'"
    ))
    .await
}

async fn becomes(db: &Database<'_>, name: &str, wanted: &str) {
    for _ in 0..150 {
        if state(db, name).await == wanted {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!(
        "source {name} is {:?}, not {wanted:?}",
        state(db, name).await
    );
}

fn refuse(fixture: &Movies, name: &str) {
    let path = format!("/artist/{name}");
    fixture.route(&path, StatusCode::FORBIDDEN, json!({}), HeaderMap::new());
}

fn answer(fixture: &Movies, name: &str) {
    let id = name.parse::<u32>().unwrap();
    let artist = json!({"id":id,"name":format!("Artist {id}"),"type":"artist"});
    fixture.document(&format!("/artist/{name}"), artist);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_provider_without_a_key_rests_only_when_it_refuses_everything() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", "deezer".into());
    service.cli(&["migrate"]).await;
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let deezer = async || -> Value {
        let stats = server.api().get("/stats", 200).await.json();
        let all = stats["providers"].as_array().unwrap();
        all.iter()
            .find(|row| row["provider"] == "deezer")
            .unwrap()
            .clone()
    };

    // One refusal is about that request. The others go on.
    refuse(&fixture, "101");
    answer(&fixture, "102");
    ask(&db, &["101"]).await;
    becomes(&db, "101", "waiting request_refused 1").await;
    ask(&db, &["102"]).await;
    becomes(&db, "102", "ready - 0").await;
    let row = deezer().await;
    assert_eq!(row["paused"], false);
    assert_eq!(row["reason"], Value::Null, "{row}");

    // The answer forgot the first refusal, so three more are needed. The one
    // that closes the provider was no attempt.
    for name in ["201", "202", "203", "204"] {
        refuse(&fixture, name);
    }
    ask(&db, &["201"]).await;
    becomes(&db, "201", "waiting request_refused 1").await;
    ask(&db, &["202"]).await;
    becomes(&db, "202", "waiting request_refused 1").await;
    assert_eq!(deezer().await["reason"], Value::Null);
    ask(&db, &["203"]).await;
    becomes(&db, "203", "waiting request_refused 0").await;
    let rest = "SELECT round(extract(epoch FROM next_start_at-now())/300) FROM heya.providers WHERE provider='deezer'";
    assert_eq!(db.sql(rest).await, "1");
    // The figures are up to some seconds old.
    let row = eventually("the refusal on the status page", async || {
        let row = deezer().await;
        (!row["reason"].is_null()).then_some(row)
    })
    .await;
    assert_eq!(row["paused"], false);
    assert_eq!(row["reason"], "requests_refused");
    let since = row["since"].clone();
    assert!(since.is_string());

    // Nothing is sent while it rests.
    ask(&db, &["204"]).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(fixture.count("/artist/204"), 0);

    // Refused again after the rest: twice as long, and still the same stop.
    let wake = "UPDATE heya.providers SET next_start_at=now() WHERE provider='deezer'";
    db.sql(wake).await;
    eventually("a longer rest", async || {
        (db.sql(rest).await == "2").then_some(())
    })
    .await;
    let row = deezer().await;
    assert_eq!(row["reason"], "requests_refused");
    assert_eq!(row["since"], since);

    // It answers again, and everything that waited gets its answer.
    for name in ["101", "201", "202", "203", "204"] {
        answer(&fixture, name);
    }
    db.sql(wake).await;
    db.sql("UPDATE heya.sources SET retry_at=now() WHERE provider='deezer' AND state='waiting'")
        .await;
    for name in ["101", "201", "202", "203", "204"] {
        becomes(&db, name, "ready - 0").await;
    }
    eventually("no refusal on the status page", async || {
        deezer().await["reason"].is_null().then_some(())
    })
    .await;
    worker.stop().await;
    server.stop().await;
}

/// AcoustID asks for the key of the person with each lookup. The service itself
/// needs only the key of the application, and opens again by itself.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn acoustid_is_ready_with_the_key_of_the_application() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let closed = "SELECT coalesce(blocked_until::text,'open') FROM providers
                  WHERE provider='acoustid'";
    let worker = service.start("worker").await;
    assert_eq!(db.sql(closed).await.trim(), "infinity");
    worker.stop().await;
    service
        .settings
        .insert("HEYA_METADATA_ACOUSTID_APP_KEY", "made-up".into());
    let worker = service.start("worker").await;
    assert_eq!(db.sql(closed).await.trim(), "open");
    worker.stop().await;
}
