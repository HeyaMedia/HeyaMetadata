use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, header};
use serde_json::json;
use tokio::task::JoinSet;

use super::fixtures::Movies;
use super::support::{Postgres, Service};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn webp_files(path: &Path) -> usize {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                webp_files(&entry.path())
            } else {
                usize::from(entry.path().extension().is_some_and(|ext| ext == "webp"))
            }
        })
        .sum()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn preview_cache_and_activity_visibility() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let cache = tempfile::tempdir().unwrap();
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        (
            "HEYA_METADATA_DATA_DIR",
            cache.path().to_str().unwrap().to_owned(),
        ),
    ]);
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "cache-test"]).await;
    fixture.image(
        "/preview",
        STANDARD.decode(PNG).unwrap(),
        Duration::from_millis(150),
    );
    fixture.reply(77, 200, json!({"title":"Private film","poster_path":"/poster.jpg","backdrop_path":"/background.jpg"}));
    let server = service.start("serve").await;
    let api = server.api();
    let worker = service.start("worker").await;
    let entity = api.discover(&token, "movie", "77").await;
    worker.stop().await;
    let reply = api.get("/stats/activity", 200).await;
    assert!(
        reply.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("no-store")
    );
    let feed = reply.json();
    // The worker goes on with what follows the film until it is stopped, and
    // how far it gets depends on the machine.
    let done: i64 = db
        .sql(
            "SELECT count(*) FROM heya.sources
             WHERE state<>'failed' AND checked_at>=now()-interval '1 hour'",
        )
        .await
        .parse()
        .unwrap();
    assert!(done >= 1);
    assert_eq!(
        feed["throughput"],
        json!({"completed_5m":done,"completed_1h":done,"failed_5m":0})
    );
    assert_eq!(feed["jobs"][0]["entity_id"], entity);
    assert_eq!(feed["jobs"][0]["title"], "Private film");
    let public = api
        .send(
            api.request(Method::GET, "/stats/activity", None)
                .header(header::HOST, "invalid.example"),
            200,
        )
        .await;
    assert!(!public.text().contains("Private film"));
    let record = api
        .authenticated(&token, &format!("/v1/catalog/{entity}"), 200)
        .await;
    let artwork = record["record"]["artwork"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(artwork, BTreeSet::from(["/poster.jpg", "/background.jpg"]));
    let page = api
        .get(&format!("/catalog/{entity}?tab=artwork"), 200)
        .await;
    assert!(
        page.text()
            .contains("href=\"https://image.tmdb.org/t/p/original/poster.jpg\"")
    );
    assert!(!page.text().contains("src=\"https://image.tmdb.org/"));
    let mut seen = BTreeSet::new();
    let urls = page
        .text()
        .split("src=\"/images/v1/")
        .skip(1)
        .filter_map(|src| {
            let (filename, _) = src.split_once('"')?;
            let hex = filename.strip_suffix(".webp")?;
            if hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'f' | b'0'..=b'9'))
                && seen.insert(filename)
            {
                Some(format!("/images/v1/{filename}"))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert!(urls.len() >= 2);
    let url = &urls[0];
    api.get(&format!("/images/v1/{}.webp", "f".repeat(64)), 404)
        .await;
    assert_eq!(fixture.count("/preview"), 0);
    let mut readers = JoinSet::new();
    for _ in 0..8 {
        let (api, url) = (api.clone(), url.clone());
        readers.spawn(async move { api.get(&url, 200).await });
    }
    let mut responses = Vec::new();
    while let Some(response) = readers.join_next().await {
        responses.push(response.unwrap());
    }
    assert_eq!(fixture.count("/preview"), 1);
    assert_eq!(
        responses
            .iter()
            .filter(|reply| reply.headers["x-heya-image-cache"] == "miss")
            .count(),
        1
    );
    let first = &responses[0];
    assert_eq!(&first.body[..4], b"RIFF");
    assert_eq!(&first.body[8..12], b"WEBP");
    assert_eq!(first.headers[header::CONTENT_TYPE], "image/webp");
    assert!(
        first.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    let etag = format!("W/{}", first.headers[header::ETAG].to_str().unwrap());
    let unchanged = api
        .send(
            api.request(Method::GET, url, None)
                .header(header::IF_NONE_MATCH, etag),
            304,
        )
        .await;
    assert!(unchanged.body.is_empty());
    assert_eq!(webp_files(cache.path()), 1);
    fixture.image("/preview", b"broken".to_vec(), Duration::ZERO);
    for _ in 0..2 {
        api.get(&urls[1], 404).await;
    }
    assert_eq!(fixture.count("/preview"), 2);
    let usage = api.get("/stats", 200).await.json()["image_cache"].take();
    assert_eq!(
        usage,
        json!({"files":1,"bytes":first.body.len(),"limit_bytes":5_000_000_000_u64,"hits":8,"misses":2,"failures":1})
    );
    server.stop().await;

    let server = service.start("serve").await;
    let api = server.api();
    assert_eq!(api.get(url, 200).await.body, first.body);
    let usage = api.get("/stats", 200).await.json()["image_cache"].take();
    assert_eq!(usage["files"], 1);
    assert_eq!(usage["hits"], 1);
    assert_eq!(usage["misses"], 0);
    assert_eq!(fixture.count("/preview"), 2);
    server.stop().await;

    let server = service.start("serve").await;
    let api = server.api();
    let visitor = |path| {
        api.request(Method::GET, path, None)
            .header(header::HOST, "heya.media")
            .header("x-forwarded-for", "203.0.113.8")
    };
    assert_eq!(api.send(visitor(url), 200).await.body, first.body);
    let feed = api.send(visitor("/stats/activity"), 200).await.json();
    assert!(
        feed["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|job| job["entity_id"].is_null() && job["title"].is_null())
    );
    server.stop().await;
}

/// During an update two versions run beside each other. The new one takes the
/// pictures over when the old one has ended.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_next_version_takes_the_pictures_over() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let cache = tempfile::tempdir().unwrap();
    let mut service = Service::metadata(db.url());
    service.settings.insert(
        "HEYA_METADATA_DATA_DIR",
        cache.path().to_str().unwrap().to_owned(),
    );
    service.cli(&["migrate"]).await;
    let picture = format!("/images/v1/{}.webp", "a".repeat(64));
    let old = service.start("serve").await;
    old.api().get(&picture, 404).await;
    let name = picture.rsplit('/').next().unwrap();
    let new = service.start("serve").await;
    let api = new.api();
    api.get("/health/ready", 200).await;
    // What the old one saved last is there for the new one.
    fs::write(
        cache.path().join("previews-v1").join(name),
        b"RIFF1234WEBPdata",
    )
    .unwrap();
    let asked = tokio::spawn(async move { api.get(&picture, 200).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!asked.is_finished());
    old.stop().await;
    assert_eq!(asked.await.unwrap().text(), "RIFF1234WEBPdata");
    new.stop().await;
}
