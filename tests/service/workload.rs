use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::{task::JoinSet, time::sleep};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service, eventually};

#[derive(Clone)]
struct Caller {
    api: Api,
    token: String,
}

impl Caller {
    async fn get(&self, path: &str, status: u16) -> Value {
        self.api.authenticated(&self.token, path, status).await
    }

    async fn post(&self, path: &str, body: Value, status: u16) -> Value {
        self.api.post(&self.token, path, &body, status).await
    }

    async fn request(&self, receipt: &Value, status: u16) -> Value {
        self.get(
            &format!("/v1/requests/{}", receipt["request_id"].as_str().unwrap()),
            status,
        )
        .await
    }

    async fn wait(&self, receipt: &Value, state: &str) -> Value {
        assert_eq!(receipt["state"], "pending");
        eventually(state, async || {
            let current = self.request(receipt, 200).await;
            match current["state"].as_str().unwrap() {
                "running" | "queued" => None,
                status => {
                    assert_eq!(status, state, "{current}");
                    Some(current)
                }
            }
        })
        .await
    }

    async fn discover(&self, kind: &str, scheme: &str, id: &str, status: u16) -> Value {
        self.post(
            "/v1/discoveries",
            json!({"kind":kind,"ids":{(scheme):id}}),
            status,
        )
        .await
    }

    async fn fetch(&self, kind: &str, scheme: &str, id: &str) -> String {
        self.api.discover_by(&self.token, kind, scheme, id).await
    }
}

async fn concurrent<T, F, Fut>(jobs: usize, workers: usize, run: F) -> Vec<T>
where
    T: Send + 'static,
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    let run = Arc::new(run);
    let mut group = JoinSet::new();
    for worker in 0..workers {
        let run = run.clone();
        group.spawn(async move {
            let mut rows = Vec::new();
            for i in (worker..jobs).step_by(workers) {
                rows.push((i, run(i).await));
            }
            rows
        });
    }
    let mut results = Vec::with_capacity(jobs);
    while let Some(worker) = group.join_next().await {
        results.extend(worker.unwrap());
    }
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, value)| value).collect()
}

fn mbid(n: usize) -> String {
    Uuid::from_u128(0x00000000_0000_4000_8000_000000000000 + n as u128).to_string()
}

fn calls(stub: &Movies) -> usize {
    stub.paths().values().sum()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL; runs a synthetic workload of over 10,000 requests"]
async fn catalog_workload_and_failure_recovery() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let mut clients = Vec::new();
    for index in 0..10 {
        let token = service
            .cli(&["client", "add", &format!("server-{index}")])
            .await;
        clients.push(Caller {
            api: running.api(),
            token,
        });
    }
    let first = flood(&clients, &stub, &db).await;
    let api = &clients[0];
    let first_worker = service.start("worker").await;
    let second_worker = service.start("worker").await;
    api.wait(&first, "ready").await;
    replay(api, &stub, &db).await;
    fairness(api, &stub, &db, &service).await;
    failures(api, &stub, &db, &service).await;
    first_worker.stop().await;
    second_worker.stop().await;
    limits(api, &stub, &db, &service).await;
    crashes(api, &stub, &db, &service).await;
    quotas(&clients, &db).await;
    running.stop().await;
}

async fn flood(clients: &[Caller], stub: &Movies, db: &Database<'_>) -> Value {
    stub.reply(
        603,
        200,
        json!({"title":"Fixture","credits":{"cast":[{"id":321,"name":"Fixture actor"}]}}),
    );
    let handles: Arc<[_]> = clients.to_vec().into();
    let receipts = concurrent(1000, 16, move |i| {
        let client = handles[i % 10].clone();
        async move { client.discover("movie", "tmdb", "603", 202).await }
    })
    .await;
    assert!(
        receipts
            .iter()
            .enumerate()
            .all(|(i, row)| row == &receipts[i % 10])
    );
    assert_eq!(
        receipts
            .iter()
            .map(|row| row["request_id"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        10
    );
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, "1");
    for (index, client) in clients.iter().enumerate() {
        client.request(&receipts[(index + 1) % 10], 404).await;
    }
    receipts[0].clone()
}

async fn replay(api: &Caller, stub: &Movies, db: &Database<'_>) {
    assert_eq!(calls(stub), 1);
    assert_eq!(db.sql("SELECT count(*) FROM catalog_change").await, "1");
    assert_eq!(db.sql("SELECT count(*) FROM dependency").await, "1");
    db.sql("CREATE TEMP TABLE seed AS SELECT n::text AS external,gen_random_uuid() AS id FROM generate_series(10000,19999) n;
        INSERT INTO entity(id,kind) SELECT id,'movie' FROM seed;
        INSERT INTO claim(kind,scheme,value,entity_id) SELECT 'movie','tmdb',external,id FROM seed;
        INSERT INTO projection(entity_id,language,revision,body,links,names)
            SELECT id,'en-US',1,jsonb_set(jsonb_set(body,'{id}',to_jsonb(id)),'{ids,tmdb}',to_jsonb(external)),
            '[]',names FROM seed CROSS JOIN projection;
        INSERT INTO source_record(provider,kind,external,language,document,revision,fresh_until,generation,requested_by,state,deadline,entity_id)
            SELECT 'tmdb','movie',external,'en-US',jsonb_build_object('id',external::int,'title','Fixture'),1,
            now()+interval '1 day',gen_random_uuid(),gen_random_uuid(),'ready',now(),id FROM seed").await;
    let ids = db
        .sql("SELECT entity_id FROM claim WHERE scheme='tmdb' AND kind='movie' AND value<>'603'")
        .await;
    let ids: Arc<[_]> = ids.lines().map(str::to_owned).collect::<Vec<_>>().into();
    assert_eq!(ids.len(), 10_000);
    let start = Instant::now();
    let client = api.clone();
    concurrent(100, 8, move |page| {
        let ids = ids.clone();
        let client = client.clone();
        async move {
            let items = ids[page * 100..page * 100 + 100]
                .iter()
                .map(|id| json!({"id":id,"revision":1}))
                .collect::<Vec<_>>();
            let result = client.post("/v1/batch", json!({"items":items}), 200).await;
            let rows = result.as_array().unwrap();
            assert_eq!(rows.len(), 100);
            assert!(rows.iter().all(|row| row["state"] == "unchanged"));
        }
    })
    .await;
    eprintln!(
        "Replayed 10,000 revisions in {:.2}s",
        start.elapsed().as_secs_f64()
    );
    let client = api.clone();
    concurrent(10_000, 12, move |i| {
        let client = client.clone();
        async move {
            let id = i + 10_000;
            let result = client
                .post(&format!("/v1/movies/tmdb/{id}/ensure"), json!({}), 200)
                .await;
            assert_eq!(result["revision"], 1);
            assert_eq!(result["movie"]["id"], id);
        }
    })
    .await;
    db.sql("UPDATE source_record SET fresh_until=now()-interval '1 second'")
        .await;
    sleep(Duration::from_millis(3200)).await;
    assert_eq!(calls(stub), 1);
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, "1");
    assert_eq!(db.sql("SELECT count(*) FROM catalog_change").await, "1");
}

async fn fairness(api: &Caller, stub: &Movies, db: &Database<'_>, service: &Service) {
    db.sql("UPDATE provider_gate SET interval_ms=1 WHERE provider='musicbrainz'")
        .await;
    for n in 1..=26 {
        let id = mbid(n);
        stub.document(
            &format!("/ws/2/artist/{id}"),
            json!({"id":mbid(26),"name":"Healthy"}),
        );
        let receipt = api.discover("artist", "musicbrainz", &id, 202).await;
        let expected = if n < 26 { "failed" } else { "ready" };
        assert_eq!(api.wait(&receipt, expected).await["attempts"], 1);
    }
    for n in 1..26 {
        api.discover("artist", "musicbrainz", &mbid(n), 409).await;
    }
    let deferred = mbid(27);
    service
        .cli(&["provider", "pause", "--source", "musicbrainz"])
        .await;
    api.discover("artist", "musicbrainz", &deferred, 503).await;
    service
        .cli(&["provider", "resume", "--source", "musicbrainz"])
        .await;
    db.sql(
        "UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='musicbrainz'",
    )
    .await;
    stub.document(
        &format!("/ws/2/artist/{deferred}"),
        json!({"id":deferred,"name":"Deferred"}),
    );
    let waiting = api.discover("artist", "musicbrainz", &deferred, 202).await;
    eventually("artist request deferred", async || {
        (db.sql(&format!(
            "SELECT deferred FROM source_record WHERE external='{deferred}'"
        ))
        .await
            == "t")
            .then_some(())
    })
    .await;
    let count = db.sql("SELECT count(*) FROM river_job").await;
    sleep(Duration::from_millis(3200)).await;
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, count);
    db.sql("UPDATE provider_gate SET next_start=now() WHERE provider='musicbrainz'")
        .await;
    api.wait(&waiting, "ready").await;
    for n in 1..=27 {
        assert_eq!(stub.count(&format!("/ws/2/artist/{}", mbid(n))), 1);
    }
}

async fn failures(api: &Caller, stub: &Movies, db: &Database<'_>, service: &Service) {
    stub.route(
        "/3/tv/775",
        StatusCode::SERVICE_UNAVAILABLE,
        json!({}),
        reqwest::header::HeaderMap::new(),
    );
    let result = api.discover("tv", "tmdb", "775", 202).await;
    for n in ["1", "2"] {
        eventually("failed attempt scheduled", async || {
            (db.sql("SELECT attempts FROM source_record WHERE external='775' AND state='queued'")
                .await
                == n)
                .then_some(())
        })
        .await;
        db.sql("UPDATE river_job SET scheduled_at=now(),state='available' WHERE state='scheduled'")
            .await;
    }
    assert_eq!(api.wait(&result, "failed").await["attempts"], 3);
    assert_eq!(stub.count("/3/tv/775"), 3);
    api.discover("tv", "tmdb", "775", 409).await;
    stub.document("/3/tv/775", json!({"id":775,"name":"Recovered"}));
    service
        .cli(&[
            "catalog",
            "retry-source",
            r#"{"kind":"tv","ids":{"tmdb":"775"}}"#,
        ])
        .await;
    eventually("recovered title", async || {
        (db.sql("SELECT state FROM source_record WHERE external='775'")
            .await
            == "ready")
            .then_some(())
    })
    .await;
    assert_eq!(
        api.discover("tv", "tmdb", "775", 200).await["state"],
        "resolved"
    );
    let release = stub.paused_json("/3/tv/776", json!({"id":776,"name":"Late response"}));
    let receipt = api.discover("tv", "tmdb", "776", 202).await;
    eventually("blocked upstream HTTP", async || {
        (stub.count("/3/tv/776") == 1).then_some(())
    })
    .await;
    db.sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE external='776'")
        .await;
    release.notify_one();
    eventually("superseded worker finished", async || {
        (db.sql("SELECT count(*) FROM river_job WHERE state='running'")
            .await
            == "0")
            .then_some(())
    })
    .await;
    assert_eq!(
        db.sql("SELECT count(*) FROM claim WHERE value='776'").await,
        "0"
    );
    assert_eq!(api.request(&receipt, 200).await["attempts"], 1);
}

async fn limits(api: &Caller, stub: &Movies, db: &Database<'_>, service: &Service) {
    let cast = (0..2500).map(|i|json!({"id":800000+i,"name":"Same name","roles":[{"character":format!("Role {i}")}]})).collect::<Vec<_>>();
    stub.document("/3/tv/801",json!({"id":801,"name":"Huge","aggregate_credits":{"cast":cast},"recommendations":{"results":[
        {"media_type":"tv","id":801,"name":"Huge"},{"media_type":"tv","id":805,"name":"Neighbor"}
    ]}}));
    stub.document(
        "/3/tv/802",
        json!({"id":802,"name":"x".repeat(2*1024*1024)}),
    );
    for season in [1, 2] {
        stub.document(&format!("/3/tv/801/season/{season}"),json!({"id":802+season,"name":"Long season","season_number":season,"episodes":[
            {"episode_number":1,"season_number":season,"name":"First","guest_stars":[{"biography":"x".repeat(season*2*1024*1024)}]}
        ]}));
    }
    let artist = mbid(91);
    let releases = (0..1000)
        .map(|i| json!({"id":mbid(9000+i),"title":format!("Record {i}")}))
        .collect::<Vec<_>>();
    stub.document(
        &format!("/ws/2/artist/{artist}"),
        json!({"id":artist,"name":"Prolific","release-groups":releases}),
    );
    let before = calls(stub);
    let first = service.start("worker").await;
    let second = service.start("worker").await;
    let show = api.fetch("tv", "tmdb", "801").await;
    let path = format!("/v1/catalog/{show}");
    assert_eq!(api.get(&path, 200).await["record"]["counts"]["cast"], 2500);
    let cast = api
        .get(
            &format!("{path}/links?relation=cast&limit=100&offset=2400"),
            200,
        )
        .await;
    assert_eq!(cast["links"].as_array().unwrap().len(), 100);
    api.get(&format!("{path}/links?limit=101"), 400).await;
    let recommendations = api
        .get(&format!("{path}/links?relation=recommendation"), 200)
        .await;
    let links = recommendations["links"].as_array().unwrap();
    assert_eq!(
        links
            .iter()
            .map(|row| row["target"]["value"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["805"]
    );
    assert_ne!(links[0]["entity_id"], show);
    assert_eq!(stub.count("/3/tv/805"), 0);
    let artist = api.fetch("artist", "musicbrainz", &artist).await;
    assert_eq!(
        api.get(&format!("/v1/catalog/{artist}"), 200).await["record"]["counts"]["release_group"],
        1000
    );
    let big = api.discover("tv", "tmdb", "802", 202).await;
    assert_eq!(
        api.wait(&big, "failed").await["error_code"],
        "invalid_response"
    );
    let season = api.fetch("season", "tmdb_order", "801/1").await;
    assert_eq!(
        api.get(&format!("/v1/catalog/{season}"), 200).await["record"]["counts"]["episode"],
        1
    );
    let huge = api.discover("season", "tmdb_order", "801/2", 202).await;
    assert_eq!(
        api.wait(&huge, "failed").await["error_code"],
        "invalid_response"
    );
    assert_eq!(calls(stub), before + 5);
    assert_eq!(
        db.sql("SELECT count(*) FROM source_record WHERE state IN ('queued','running')")
            .await,
        "0"
    );
    first.stop().await;
    second.stop().await;
}

async fn crashes(api: &Caller, stub: &Movies, db: &Database<'_>, service: &Service) {
    stub.document("/3/tv/901", json!({"id":901,"name":"Before call"}));
    stub.document("/3/tv/902", json!({"id":902,"name":"During commit"}));
    db.sql("UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='tmdb'")
        .await;
    let count = db.sql("SELECT count(*) FROM river_job").await;
    let worker = service.start("worker").await;
    let job = api.discover("tv", "tmdb", "901", 202).await;
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, count);
    worker.crash().await;
    assert_eq!(api.request(&job, 200).await["attempts"], 0);
    db.sql("UPDATE provider_gate SET next_start=now() WHERE provider='tmdb'")
        .await;
    let worker = service.start("worker").await;
    api.wait(&job, "ready").await;
    assert_eq!(stub.count("/3/tv/901"), 1);
    db.sql("CREATE FUNCTION block_publication() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(4); RETURN NEW; END $$;
        CREATE TRIGGER hold_write BEFORE INSERT ON projection FOR EACH ROW EXECUTE FUNCTION block_publication()").await;
    let stream = "SELECT head FROM stream";
    let checkpoint = db.sql(stream).await;
    let mid = api.discover("tv", "tmdb", "902", 202).await;
    eventually("publication transaction blocked", async || {
        (db.sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event='PgSleep'")
            .await
            == "1")
            .then_some(())
    })
    .await;
    worker.crash().await;
    db.sql("DROP TRIGGER hold_write ON projection; DROP FUNCTION block_publication()")
        .await;
    assert_eq!(db.sql(stream).await, checkpoint);
    assert_eq!(
        db.sql("SELECT count(*) FROM claim WHERE value='902'").await,
        "0"
    );
    db.sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE external='902'")
        .await;
    let worker = service.start("worker").await;
    assert_eq!(api.wait(&mid, "failed").await["attempts"], 1);
    api.discover("tv", "tmdb", "902", 409).await;
    assert_eq!(stub.count("/3/tv/902"), 1);
    service
        .cli(&[
            "catalog",
            "retry-source",
            r#"{"kind":"tv","ids":{"tmdb":"902"}}"#,
        ])
        .await;
    let next = (checkpoint.parse::<u64>().unwrap() + 1).to_string();
    eventually("one recovery event", async || {
        (db.sql(stream).await == next).then_some(())
    })
    .await;
    assert_eq!(stub.count("/3/tv/902"), 2);
    stub.json_after(
        "/3/tv/903",
        json!({"id":903,"name":"Late"}),
        Duration::from_secs(11),
    );
    let missed = api.discover("tv", "tmdb", "903", 202).await;
    eventually("begin timed out call", async || {
        (stub.count("/3/tv/903") == 1).then_some(())
    })
    .await;
    db.sql("UPDATE source_record SET deadline=now()+interval '13 seconds' WHERE external='903'")
        .await;
    let status = api.wait(&missed, "failed").await;
    assert_eq!(status["error_code"], "upstream_unavailable");
    assert_eq!(status["attempts"], 1);
    assert_eq!(stub.count("/3/tv/903"), 1);
    worker.stop().await;
}

async fn quotas(clients: &[Caller], db: &Database<'_>) {
    db.sql("UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='tmdb'")
        .await;
    let count = db.sql("SELECT count(*) FROM river_job").await;
    let handles: Arc<[_]> = clients.to_vec().into();
    let rows = concurrent(500, 10, move |i| {
        let client = handles[i % 5].clone();
        async move {
            client
                .discover("tv", "tmdb", &(30000 + i).to_string(), 202)
                .await
        }
    })
    .await;
    clients[9].discover("tv", "tmdb", "999888", 429).await;
    assert_eq!(
        rows[0],
        clients[0].discover("tv", "tmdb", "30000", 202).await
    );
    assert_eq!(
        db.sql("SELECT count(*) FROM source_record WHERE state='queued' AND deferred")
            .await,
        "500"
    );
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, count);
}
