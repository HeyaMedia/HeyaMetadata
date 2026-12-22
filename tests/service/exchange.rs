use std::fs::{self, File};
use std::path::PathBuf;

use reqwest::{Method, header};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

struct Show<'a> {
    service: &'a Service,
    db: &'a Database<'a>,
    id: String,
}

impl Show<'_> {
    async fn cached(&self) -> Value {
        self.service.json(&["metadata", "cached", &self.id]).await
    }

    async fn sync(&self) -> Value {
        self.service.json(&["metadata", "sync"]).await
    }

    async fn refresh(&self) -> Value {
        self.service.json(&["metadata", "refresh", "shows"]).await["queued"].take()
    }

    async fn configure(&self, option: &str, value: &str) {
        self.service
            .cli(&["library", "configure", "shows", option, value])
            .await;
    }

    async fn fingerprint(&self) -> String {
        self.db
            .sql(&format!(
                "SELECT evidence_fingerprint FROM entity_metadata WHERE entity_id='{}'",
                self.id
            ))
            .await
    }

    async fn scheduled(&self) -> String {
        self.service.cli(&["cron", "run", "metadata_refresh"]).await;
        let worker = self.service.start("worker").await;
        eventually("scheduled metadata refresh", async || {
            (self.db.sql("SELECT outcome FROM task_runs WHERE task='metadata_refresh' ORDER BY job_key DESC LIMIT 1").await == "completed").then_some(())
        }).await;
        worker.stop().await;
        self.db.sql("SELECT changed_count FROM task_runs WHERE task='metadata_refresh' ORDER BY job_key DESC LIMIT 1").await
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and HEYA_TEST_BACKEND set to the heya binary"]
async fn scanner_handoff_preserves_metadata_and_local_edits() {
    let binary =
        PathBuf::from(std::env::var_os("HEYA_TEST_BACKEND").expect("HEYA_TEST_BACKEND binary"))
            .canonicalize()
            .expect("HEYA_TEST_BACKEND binary");
    let pg = Postgres::start("256m").await;
    let upstream = pg.database("metadata").await;
    let db = pg.database("backend").await;
    let stub = Movies::start().await;
    let mut metadata = Service::metadata(upstream.url());
    metadata
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    metadata.cli(&["migrate"]).await;
    let token = metadata.cli(&["client", "add", "scanner"]).await;
    let running = metadata.start("serve").await;
    let api = running.api();
    let origin = api
        .get("/health/live", 200)
        .await
        .url
        .origin()
        .ascii_serialization();
    let metadata_cache = tempfile::tempdir().unwrap();
    let mut backend = Service::new(binary, "HEYA_DATABASE_URL", db.url());
    backend.settings.extend([
        (
            "HEYA_DATA_DIR",
            metadata_cache.path().to_str().unwrap().to_owned(),
        ),
        ("HEYA_METADATA_URL", origin),
        ("HEYA_METADATA_TOKEN", token.clone()),
    ]);
    backend.cli(&["migrate"]).await;

    let folder = tempfile::tempdir().unwrap();
    let series = folder.path().join("First (2020)");
    fs::create_dir(&series).unwrap();
    File::create(series.join("First (2020) - S01E01.mkv")).unwrap();
    let nfo = series.join("tvshow.nfo");
    fs::write(&nfo, "<tvshow><tvmazeid>299</tvmazeid></tvshow>").unwrap();
    stub.document("/shows/299", json!({"id":299,"name":"First published"}));
    let root = folder.path().to_str().unwrap();
    backend.cli(&["library", "add", "shows", "tv", root]).await;
    backend
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    let scan = || backend.cli(&["library", "scan", "shows"]);
    scan().await;
    // An ID without a matching title and year is insufficient to identify a sidecar.
    assert_eq!(
        db.sql("SELECT count(*) FROM entities_details WHERE key='tvmaze'")
            .await,
        "0"
    );
    fs::write(
        &nfo,
        "<tvshow><title>First</title><year>2020</year><tvmazeid>299</tvmazeid></tvshow>",
    )
    .unwrap();
    scan().await;
    let items = backend.json(&["library", "items", "shows"]).await;
    let id = items
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "tv")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let show = Show {
        service: &backend,
        db: &db,
        id,
    };
    assert_eq!(show.cached().await["state"], "queued");
    assert_eq!(db.sql("SELECT value FROM entities_details d JOIN entities e ON e.id=d.entity_id WHERE e.kind='series' AND d.key='tvmaze'").await, "299");
    assert_eq!(db.sql("SELECT count(*) FROM entity_metadata m JOIN entities e ON e.id=m.entity_id WHERE e.kind='series'").await, "1");
    assert!(!show.cached().await.to_string().contains(root));
    backend
        .cli(&[
            "metadata",
            "edit",
            &show.id,
            r#"{"title":"Local override"}"#,
        ])
        .await;
    assert_eq!(show.sync().await["submitted"], 1);
    assert_eq!(show.cached().await["state"], "pending");
    let worker = metadata.start("worker").await;
    let edition = eventually("pending scanner lookup to bind", async || {
        show.sync().await;
        let snapshot = show.cached().await["snapshot"].take();
        (!snapshot.is_null()).then_some(snapshot)
    })
    .await;
    assert_eq!(edition["record"]["title"], "First published");
    stub.document("/shows/299", json!({"id":299,"name":"New edition"}));
    upstream
        .sql(
            "UPDATE source_record SET fresh_until=now() WHERE provider='tvmaze' AND external='299'",
        )
        .await;
    let entity = show.cached().await["entity_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let receipt = api
        .post(
            &token,
            &format!("/v1/catalog/{entity}/ensure"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(&token, &receipt).await;
    show.sync().await;
    assert_eq!(
        show.cached().await["snapshot"]["record"]["title"],
        "New edition"
    );
    let prior = show.fingerprint().await;
    assert!(!prior.is_empty());
    refreshes(&show).await;
    File::create(series.join("First (2020) - S01E02.mkv")).unwrap();
    scan().await;
    let cached = show.cached().await;
    assert_eq!(show.fingerprint().await, prior);
    assert_eq!(cached["local_edits"], json!({"title":"Local override"}));
    assert_eq!(show.sync().await["submitted"], 0);
    worker.stop().await;
    cards(&backend, &show.id).await;

    backend
        .cli_result(
            &[
                "metadata",
                "enqueue",
                &show.id,
                r#"{"kind":"tv","ids":{"tvmaze":"321"}}"#,
                "--retry",
            ],
            false,
        )
        .await;
    backend
        .cli(&[
            "metadata",
            "enqueue",
            &show.id,
            r#"{"kind":"tv","ids":{"tvmaze":"299"}}"#,
            "--retry",
        ])
        .await;
    assert_eq!(show.cached().await["state"], "queued");
    File::create(series.join("First (2020) - S01E03.mkv")).unwrap();
    scan().await;
    assert_eq!(show.fingerprint().await, prior);
    fs::write(
        &nfo,
        "<tvshow><title>First</title><year>2020</year><tvmazeid>300</tvmazeid></tvshow>",
    )
    .unwrap();
    scan().await;
    assert_ne!(show.fingerprint().await, prior);
    let reset = show.cached().await;
    assert_eq!(reset["state"], "queued");
    assert!(reset["entity_id"].is_null() && reset["snapshot"].is_null());
    running.stop().await;
}

async fn refreshes(show: &Show<'_>) {
    assert_eq!(
        show.db
            .sql("SELECT refreshed_at IS NOT NULL FROM entity_metadata WHERE match_state='ready'")
            .await,
        "t"
    );
    assert_eq!(show.refresh().await, 1);
    assert_eq!(show.refresh().await, 0);
    assert_eq!(show.sync().await["reads"], 1);
    let cached = show.cached().await;
    assert_eq!(cached["refresh_pending"], false);
    assert_eq!(cached["snapshot"]["record"]["title"], "New edition");
    assert_eq!(show.scheduled().await, "0");
    show.db
        .sql("UPDATE entity_metadata SET refreshed_at=now()-interval '8 days' WHERE match_state='ready'")
        .await;
    assert_eq!(show.scheduled().await, "1");
    if show.cached().await["refresh_pending"] == true {
        assert_eq!(show.sync().await["reads"], 1);
    }
    assert_eq!(show.scheduled().await, "0");
    show.db
        .sql("UPDATE entity_metadata SET next_retry_at=now()+interval '1 hour',attempts=4 WHERE match_state='ready'")
        .await;
    assert_eq!(show.refresh().await, 0);
    assert_eq!(
        show.db
            .sql("SELECT next_retry_at>now() AND attempts=4 FROM entity_metadata WHERE match_state='ready'")
            .await,
        "t"
    );
    show.db
        .sql("UPDATE entity_metadata SET next_retry_at=NULL,last_error='unknown',refreshed_at=NULL WHERE match_state='ready'")
        .await;
    assert_eq!(show.scheduled().await, "0");
    assert_eq!(show.refresh().await, 1);
    assert_eq!(show.sync().await["reads"], 1);
    show.configure("--enrich", "false").await;
    show.service
        .cli_result(&["metadata", "refresh", "shows"], false)
        .await;
    show.db
        .sql("UPDATE entity_metadata SET next_retry_at=now() WHERE match_state='ready'")
        .await;
    assert_eq!(show.sync().await["reads"], 0);
    assert_eq!(show.cached().await["refresh_pending"], true);
    show.configure("--enrich", "true").await;
    assert_eq!(show.sync().await["reads"], 1);
}

async fn cards(backend: &Service, series: &str) {
    let credentials = backend.create_backend_account("viewer", "shows").await;
    let running = backend.start("serve").await;
    let api = running.api();
    let session = api
        .send(
            api.request(Method::POST, "/v1/sessions", None)
                .header(header::CONTENT_TYPE, "application/json")
                .body(credentials.to_string()),
            200,
        )
        .await
        .json();
    let token = session["token"].as_str().unwrap();
    let cards = api
        .authenticated(token, "/v1/items?flat=true&limit=200", 200)
        .await;
    let cards = cards.as_array().unwrap();
    let card = cards.iter().find(|row| row["id"] == series).unwrap();
    assert_eq!(card["title"], "Local override");
    assert_eq!(card["metadata_state"], "ready");
    assert_eq!(
        cards.iter().filter(|row| row["kind"] == "episode").count(),
        2
    );
    assert!(
        cards
            .iter()
            .all(|row| row.get("snapshot").is_none() && row.get("evidence").is_none())
    );
    running.stop().await;
}
