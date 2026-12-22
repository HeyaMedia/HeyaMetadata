use std::collections::HashSet;
use std::future::Future;
use std::time::Instant;

use reqwest::{Method, header};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Reply, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn movies_and_service_framework() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    framework(&service, &db).await;
    if let Some(binary) = std::env::var_os("HEYA_TEST_BACKEND") {
        let binary = std::path::PathBuf::from(binary)
            .canonicalize()
            .expect("HEYA_TEST_BACKEND binary");
        let backend_db = pg.database("backend").await;
        let backend = Service::new(&binary, "HEYA_DATABASE_URL", backend_db.url());
        framework(&backend, &backend_db).await;
        Service::metadata(backend_db.url())
            .cli_result(&["migrate"], false)
            .await;
        Service::new(binary, "HEYA_DATABASE_URL", db.url())
            .cli_result(&["stats"], false)
            .await;
    }
    movie_requests(&service, &db, &fixture).await;
}

async fn framework(service: &Service, db: &Database<'_>) {
    service.cli_result(&["stats"], false).await;
    service.cli(&["migrate"]).await;
    service.cli(&["migrate"]).await;
    let spec = service.json(&["openapi"]).await;
    let server = service.start("serve").await;
    let api = server.api();
    for path in ["/health/live", "/health/ready", "/docs", "/docs/scalar.js"] {
        assert!(!api.get(path, 200).await.body.is_empty(), "{path}");
    }
    assert_eq!(api.get("/openapi.json", 200).await.json(), spec);
    let started = Instant::now();
    let mut stats = api.get("/stats", 200).await.json();
    let mut cli = service.json(&["stats", "--json"]).await;
    let elapsed = started.elapsed().as_secs().cast_signed() + 1;
    if let (Some(earlier), Some(later)) = (
        stats["providers"].as_array_mut(),
        cli["providers"].as_array_mut(),
    ) {
        assert_eq!(earlier.len(), later.len());
        for (earlier, later) in earlier.iter_mut().zip(later) {
            if let Some(previous) = earlier["next_credit_seconds"].as_i64() {
                let current = later
                    .as_object_mut()
                    .unwrap()
                    .remove("next_credit_seconds")
                    .unwrap()
                    .as_i64()
                    .unwrap();
                earlier
                    .as_object_mut()
                    .unwrap()
                    .remove("next_credit_seconds");
                assert!((0..=elapsed).contains(&(previous - current)));
            }
        }
    }
    // The HTTP process exposes its in-memory cache metrics alongside database stats.
    if let Some(cache) = stats.as_object_mut().unwrap().remove("image_cache") {
        assert_eq!(cache["files"], 0);
        assert_eq!(cache["hits"], 0);
        assert!(cache["limit_bytes"].as_u64().unwrap() > 0);
    }
    assert_eq!(stats, cli);
    service.cli(&["queue-ping"]).await;
    assert_eq!(
        service.json(&["stats", "--json"]).await["queue"]["waiting"],
        1
    );
    let worker = service.start("worker").await;
    eventually("queue probe completion", async || {
        (db.sql("SELECT state FROM river_job WHERE kind='probe'")
            .await
            == "completed")
            .then_some(())
    })
    .await;
    worker.stop().await;
    db.sql("ALTER TABLE service_identity RENAME TO offline")
        .await;
    api.get("/health/live", 200).await;
    api.get("/health/ready", 503).await;
    db.sql("ALTER TABLE offline RENAME TO service_identity")
        .await;
    api.get("/health/ready", 200).await;
    server.stop().await;
}

#[derive(Clone)]
struct Client {
    api: Api,
    token: String,
}

impl Client {
    async fn movie(
        &self,
        movie: impl std::fmt::Display,
        lang: &str,
        method: Method,
        code: u16,
    ) -> Reply {
        let suffix = if method == Method::POST {
            "/ensure"
        } else {
            ""
        };
        let route = format!("/v1/movies/tmdb/{movie}{suffix}?language={lang}");
        let token = (!self.token.is_empty()).then_some(self.token.as_str());
        self.api
            .send(self.api.request(method, &route, token), code)
            .await
    }

    async fn get(&self, movie: impl std::fmt::Display, code: u16) -> Reply {
        self.movie(movie, "en-US", Method::GET, code).await
    }

    async fn ensure(&self, movie: u32, lang: &str) -> String {
        let reply = self.movie(movie, lang, Method::POST, 202).await;
        let path = reply.headers[header::LOCATION].to_str().unwrap();
        let receipt = reply.json();
        assert_eq!(
            path,
            format!("/v1/requests/{}", receipt["request_id"].as_str().unwrap())
        );
        path.to_owned()
    }

    async fn receipt(&self, path: &str, code: u16) -> Reply {
        self.api
            .send(self.api.request(Method::GET, path, Some(&self.token)), code)
            .await
    }

    async fn wait(&self, path: &str, state: &str) -> Value {
        eventually(state, async || {
            let progress = self.receipt(path, 200).await.json();
            (progress["state"] == state).then_some(progress)
        })
        .await
    }
}

async fn concurrent<T, F>(count: usize, parallel: usize, job: impl Fn(usize) -> F) -> Vec<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let mut output = Vec::with_capacity(count);
    let mut tasks = JoinSet::new();
    for index in 0..count {
        let future = job(index);
        tasks.spawn(async move { (index, future.await) });
        if tasks.len() == parallel {
            output.push(tasks.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(result) = tasks.join_next().await {
        output.push(result.unwrap());
    }
    output.sort_by_key(|(index, _)| *index);
    output.into_iter().map(|(_, value)| value).collect()
}

async fn expire(db: &Database<'_>) {
    db.sql("UPDATE source_record SET fresh_until=now()-interval '1 day' WHERE provider='tmdb' AND kind='movie' AND external='42'").await;
}

async fn movie_requests(service: &Service, db: &Database<'_>, fixture: &Movies) {
    const FETCHES: &str = "SELECT count(*) FROM river_job WHERE kind='fetch_source'";
    let server = service.start("serve").await;
    let api = server.api();
    let alice = Client {
        api: api.clone(),
        token: service.cli(&["client", "add", "alice"]).await,
    };
    let bob = Client {
        api: api.clone(),
        token: service.cli(&["client", "add", "bob"]).await,
    };
    let public = Client {
        api: api.clone(),
        token: String::new(),
    };

    let landing = api.get("/", 200).await;
    assert!(landing.text().contains("Browse the catalogue"));
    let version = api.get("/openapi.json", 200).await.json()["info"]["version"]
        .as_str()
        .unwrap()
        .to_owned();
    for asset in ["status.css", "catalogue.js", "graph.js"] {
        assert!(
            landing
                .text()
                .contains(&format!("\"/{asset}?v={version}\""))
        );
    }
    assert!(
        api.get("/status", 200)
            .await
            .text()
            .contains("data-stat=\"movies.cached\"")
    );
    assert!(
        api.get("/status.css", 200).await.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("text/css")
    );
    public.get(42, 401).await;
    alice.movie(42, "xx", Method::GET, 400).await;
    assert_eq!(
        alice.get("invalid", 400).await.json()["code"],
        "invalid_parameters"
    );
    alice.get(0, 400).await;
    alice.get(42, 404).await;
    assert!(fixture.empty());
    let receipts = concurrent(48, 12, |index| {
        let client = if index % 2 == 0 {
            alice.clone()
        } else {
            bob.clone()
        };
        async move { client.ensure(42, "en-US").await }
    })
    .await;
    for parity in 0..2 {
        let distinct = receipts
            .iter()
            .skip(parity)
            .step_by(2)
            .collect::<HashSet<_>>();
        assert_eq!(distinct.len(), 1);
    }
    assert_ne!(receipts[0], receipts[1]);
    bob.receipt(&receipts[0], 404).await;
    assert_eq!(db.sql(FETCHES).await, "1");
    assert!(fixture.empty());

    let worker = service.start("worker").await;
    let replica = service.start("worker").await;
    assert_eq!(alice.wait(&receipts[0], "ready").await["attempts"], 1);
    assert_eq!(fixture.calls(42, "en-US"), 1);
    let first = alice.get(42, 200).await;
    assert_eq!(first.json()["revision"], 1);
    assert_eq!(first.headers["x-heya-freshness"], "fresh");
    api.send(
        api.request(
            Method::GET,
            "/v1/movies/tmdb/42?language=en-US",
            Some(&alice.token),
        )
        .header(header::IF_NONE_MATCH, &first.headers[header::ETAG]),
        304,
    )
    .await;
    let warm = concurrent(100, 12, |_| {
        let alice = alice.clone();
        async move { alice.movie(42, "en-US", Method::POST, 200).await.body }
    })
    .await;
    assert!(warm.iter().all(|body| body == &first.body));
    assert_eq!(db.sql(FETCHES).await, "1");
    assert_eq!(service.json(&["movie", "get", "42"]).await, first.json());
    assert_eq!(fixture.calls(42, "en-US"), 1);
    expire(db).await;
    assert_eq!(
        alice.get(42, 200).await.headers["x-heya-freshness"],
        "stale"
    );
    assert_eq!(fixture.calls(42, "en-US"), 1);
    assert_eq!(
        alice.wait(&alice.ensure(42, "en-US").await, "ready").await["revision"],
        1
    );
    alice.receipt(&receipts[0], 404).await;
    expire(db).await;
    fixture.reply(42, 200, json!({"title": "Changed"}));
    assert_eq!(
        alice.wait(&alice.ensure(42, "en-US").await, "ready").await["revision"],
        2
    );
    assert_eq!(
        alice.wait(&alice.ensure(42, "da-dk").await, "ready").await["revision"],
        1
    );
    assert_eq!(fixture.calls(42, "da-DK"), 1);
    expire(db).await;
    fixture.reply(42, 200, json!({"id": 25}));
    assert_eq!(
        alice.wait(&alice.ensure(42, "en-US").await, "failed").await["error_code"],
        "invalid_response"
    );
    assert_eq!(alice.get(42, 200).await.json()["movie"]["title"], "Changed");
    alice.movie(42, "en-US", Method::POST, 409).await;
    assert_eq!(fixture.calls(42, "en-US"), 4);
    fixture.reply(43, 404, json!({}));
    alice
        .wait(&alice.ensure(43, "en-US").await, "missing")
        .await;
    alice.movie(43, "en-US", Method::POST, 404).await;
    assert_eq!(fixture.calls(43, "en-US"), 1);
    fixture.reply(44, 429, json!({}));
    assert_eq!(
        alice.wait(&alice.ensure(44, "en-US").await, "failed").await["attempts"],
        3
    );
    alice.movie(44, "en-US", Method::POST, 409).await;
    assert_eq!(fixture.calls(44, "en-US"), 3);
    fixture.reply(45, 401, json!({}));
    assert_eq!(
        alice.wait(&alice.ensure(45, "en-US").await, "failed").await["error_code"],
        "credentials_rejected"
    );
    alice.movie(46, "en-US", Method::POST, 503).await;
    service.cli(&["provider", "resume"]).await;
    assert_eq!(
        alice.wait(&alice.ensure(46, "en-US").await, "ready").await["revision"],
        1
    );
    worker.stop().await;
    replica.stop().await;

    let worker = service.start("worker").await;
    alice.movie(44, "en-US", Method::POST, 409).await;
    assert_eq!(fixture.calls(44, "en-US"), 3);
    fixture.reply(42, 200, json!({"title": "Recovered"}));
    service.cli(&["movie", "retry", "42"]).await;
    eventually("retried movie", async || {
        (alice.get(42, 200).await.json()["movie"]["title"] == "Recovered").then_some(())
    })
    .await;
    assert_eq!(
        service.json(&["movie", "explain", "42"]).await["revision"],
        3
    );
    worker.stop().await;

    let unblock = fixture.block(47);
    let worker = service.start("worker").await;
    let receipt = alice.ensure(47, "en-US").await;
    eventually("worker entered fixture", async || {
        (fixture.calls(47, "en-US") == 1).then_some(())
    })
    .await;
    worker.crash().await;
    unblock.notify_one();
    db.sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE provider='tmdb' AND kind='movie' AND external='47'").await;
    let worker = service.start("worker").await;
    let parked = alice.wait(&receipt, "failed").await;
    assert_eq!(parked["attempts"], 1);
    assert_eq!(parked["error_code"], "expired");
    alice.movie(47, "en-US", Method::POST, 409).await;
    assert_eq!(fixture.calls(47, "en-US"), 1);
    worker.stop().await;

    // A full installation can still join work without crowding out its neighbor.
    let batch = concurrent(100, 10, |index| {
        let alice = alice.clone();
        async move {
            alice
                .ensure(1000 + u32::try_from(index).unwrap(), "en-US")
                .await
        }
    })
    .await;
    assert_eq!(alice.ensure(1000, "en-US").await, batch[0]);
    alice.movie(1100, "en-US", Method::POST, 429).await;
    bob.ensure(1100, "en-US").await;
    assert_eq!(fixture.calls(1100, "en-US"), 0);
    service.cli(&["client", "revoke", "alice"]).await;
    alice.get(42, 401).await;
    bob.get(42, 200).await;
    server.stop().await;
}
