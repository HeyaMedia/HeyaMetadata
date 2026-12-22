use reqwest::{Method, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service, eventually};

fn mbid(n: u128) -> Uuid {
    Uuid::from_u128(0x00000000_0000_4000_8000_000000000000 + n)
}

fn fixture(stub: &Movies) {
    stub.document(
        "/3/collection/1",
        json!({"id":1,"name":"Films","parts":[{"id":21,"title":"Movie"}]}),
    );
    stub.reply(21, 200, json!({"title":"Movie"}));
    stub.document(
        &format!("/ws/2/release-group/{}", mbid(31)),
        json!({"id":mbid(31),"title":"Album","releases":[{"id":mbid(32),"title":"Edition"}]}),
    );
    stub.document(
        &format!("/ws/2/release/{}", mbid(32)),
        json!({"id":mbid(32),"title":"Edition","media":[{"position":1,"track-count":1,"tracks":[
            {"id":mbid(34),"position":1,"title":"Song","recording":{"id":mbid(33),"title":"Song"}}
        ]}]}),
    );
    stub.document(
        &format!("/ws/2/recording/{}", mbid(33)),
        json!({"id":mbid(33),"title":"Song"}),
    );
    for number in [41, 42] {
        let route = format!("/3/tv/{number}");
        let mut season =
            json!({"id":number*10,"name":"Season","season_number":1,"episode_count":1});
        let episode =
            json!({"id":number*100,"name":"Episode","season_number":1,"episode_number":1});
        stub.document(
            &route,
            json!({"id":number,"name":"Show","seasons":[season]}),
        );
        season["episodes"] = json!([episode]);
        stub.document(&format!("{route}/season/1"), season);
        stub.document(&format!("{route}/season/1/episode/1"), episode);
    }
}

struct Child<'a> {
    parent: &'a str,
    kind: &'static str,
    scheme: &'static str,
    value: &'a str,
}

impl<'a> Child<'a> {
    fn new(parent: &'a str, kind: &'static str, scheme: &'static str, value: &'a str) -> Self {
        Self {
            parent,
            kind,
            scheme,
            value,
        }
    }
}

struct Check<'a> {
    service: &'a Service,
    db: &'a Database<'a>,
    stub: &'a Movies,
    backend: Option<(Service, Database<'a>)>,
    api: Api,
    token: String,
    origin: String,
}

impl Check<'_> {
    async fn get(&self, path: &str, code: u16) -> Value {
        self.api.authenticated(&self.token, path, code).await
    }

    async fn post(&self, path: &str, body: Value, code: u16) -> Value {
        self.api.post(&self.token, path, &body, code).await
    }

    async fn browser_lookup(&self, path: &str) -> Value {
        self.api
            .send(
                self.api
                    .request(Method::POST, path, Some(&self.token))
                    .header(header::ORIGIN, &self.origin)
                    .header("x-heya-local", "lookup")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body("{}"),
                200,
            )
            .await
            .json()
    }

    async fn fetch(&self, kind: &str, scheme: &str, value: &str) -> String {
        self.api.discover_by(&self.token, kind, scheme, value).await
    }

    async fn claim(&self, child: &Child<'_>) -> Uuid {
        // Child identifiers are literals in the fixture (numeric IDs, paths, or UUIDs).
        let Child {
            kind,
            scheme,
            value,
            ..
        } = child;
        assert!(
            value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-'))
        );
        let id = self.db.sql(&format!("SELECT entity_id FROM claim WHERE kind='{kind}' AND scheme='{scheme}' AND value='{value}'")).await;
        Uuid::parse_str(&id).unwrap_or_else(|_| panic!("missing claim for {kind} {scheme} {value}"))
    }

    async fn open_children(&self, children: &[Child<'_>]) -> Vec<String> {
        let before = self.stub.paths();
        let mut tickets = Vec::new();
        for child in children {
            let uid = self.claim(child).await;
            let path = format!("/v1/catalog/{uid}");
            let link = format!("/catalog/{}/lookup/{uid}", child.parent);
            assert_eq!(self.get(&link, 200).await, "unknown");
            self.api
                .send(
                    self.api
                        .request(
                            Method::GET,
                            &format!("/catalog/{uid}?from={}", child.parent),
                            None,
                        )
                        .header(header::USER_AGENT, "Googlebot"),
                    200,
                )
                .await;
            assert_eq!(self.get(&link, 200).await, "unknown");
            if child.kind == "movie" {
                self.db
                    .sql("UPDATE provider_gate SET paused=true WHERE provider='tmdb'")
                    .await;
                assert_eq!(self.get(&path, 503).await["code"], "provider_paused");
                assert_eq!(self.browser_lookup(&link).await, "paused");
                self.db
                    .sql("UPDATE provider_gate SET paused=false WHERE provider='tmdb'")
                    .await;
            }
            assert_eq!(self.browser_lookup(&link).await, "pending");
            let cli = self
                .service
                .json(&["catalog", "get", &uid.to_string()])
                .await;
            assert_eq!(cli["state"], "pending");
            let direct = self.get(&path, 202).await;
            if let Some((backend, db)) = &self.backend {
                let mut opened = backend.json(&["metadata", "get", &uid.to_string()]).await;
                assert!(
                    opened
                        .as_object_mut()
                        .unwrap()
                        .remove("retry_after")
                        .unwrap()
                        .as_u64()
                        .unwrap()
                        >= 1
                );
                assert_eq!(opened, direct);
                if child.kind == "movie" {
                    // A bound entity keeps its edition pointer while refresh shares the pending request.
                    db.sql(&format!("WITH lib AS (INSERT INTO libraries(name,kind) VALUES ('linked','movies') RETURNING id),
                        enabled AS (INSERT INTO libraries_config(library_id,key,value) SELECT id,'metadata_lookups','true' FROM lib),
                        item AS (INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind)
                            SELECT id,'linked-film','Movie','movie','Movie','movie' FROM lib RETURNING id)
                        INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,language,document_key,next_retry_at)
                        SELECT id,'ready','{uid}','en-US',repeat('a',64),now() FROM item")).await;
                    backend.cli(&["metadata", "sync"]).await;
                    let request = direct["request_id"].as_str().unwrap();
                    assert_eq!(db.sql(&format!("SELECT next_retry_at>now() AND refresh_request_key='{request}'
                        AND document_key=repeat('a',64) AND match_state='ready' AND attempts=0 AND last_error IS NULL
                        FROM entity_metadata WHERE provider_entity_key='{uid}'")).await,"t");
                }
            }
            assert_eq!(
                direct,
                self.post(&format!("{path}/ensure"), json!({}), 202).await
            );
            let evidence = json!({"kind":child.kind,"ids":{(child.scheme):child.value}});
            assert_eq!(
                direct,
                self.post("/v1/discoveries", evidence.clone(), 202).await
            );
            let durable = self
                .post(
                    "/v1/lookups",
                    json!({"key":Uuid::new_v4(),"evidence":evidence,"sections":[]}),
                    202,
                )
                .await;
            assert_eq!(self.get(&link, 200).await, "pending");
            assert_eq!(
                self.db
                    .sql(&format!(
                        "SELECT count(*) FROM source_record WHERE kind='{}' AND external='{}'",
                        child.kind, child.value
                    ))
                    .await,
                "1"
            );
            tickets.push((uid, path, link, direct, durable));
        }
        assert_eq!(self.stub.paths(), before);
        let worker = self.service.start("worker").await;
        for (uid, path, link, direct, durable) in &tickets {
            self.api.wait_ready(&self.token, direct).await;
            let receipt = format!("/v1/requests/{}", direct["request_id"].as_str().unwrap());
            assert_eq!(self.get(&receipt, 200).await["entity_id"], json!(uid));
            let lookup = format!("/v1/lookups/{}", durable["request_id"].as_str().unwrap());
            let resolved = eventually("linked lookup completion", async || {
                let result = self.get(&lookup, 200).await;
                match result["state"].as_str().unwrap() {
                    "pending" => None,
                    "ready" => Some(result),
                    state => panic!("unexpected lookup state {state}: {result}"),
                }
            })
            .await;
            assert_eq!(resolved["entity_id"], json!(uid));
            eventually("browser link to resolve", async || {
                (self.get(link, 200).await == "ready").then_some(())
            })
            .await;
            assert_eq!(
                self.service
                    .json(&["catalog", "get", &uid.to_string()])
                    .await,
                self.get(path, 200).await
            );
        }
        worker.stop().await;
        let added: usize = self
            .stub
            .paths()
            .iter()
            .map(|(path, count)| count - before.get(path).copied().unwrap_or_default())
            .sum();
        assert_eq!(added, children.len());
        tickets
            .into_iter()
            .map(|(uid, ..)| uid.to_string())
            .collect()
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn linked_records_share_one_request() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    check_linked(&pg, &db, Service::metadata(db.url()), false).await;
}

pub(super) async fn check_linked(
    pg: &Postgres,
    db: &Database<'_>,
    mut service: Service,
    columnar: bool,
) {
    let stub = Movies::start().await;
    fixture(&stub);
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    if columnar {
        service.cli(&["archive", "enable"]).await;
    }
    db.sql("UPDATE provider_gate SET interval_ms=10").await;
    let token = service.cli(&["client", "add", "linked"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let origin = api
        .get("/health/live", 200)
        .await
        .url
        .origin()
        .ascii_serialization();
    let mut backend = None;
    if let Some(binary) = std::env::var_os("HEYA_TEST_BACKEND") {
        let binary = std::path::PathBuf::from(binary)
            .canonicalize()
            .expect("HEYA_TEST_BACKEND binary");
        let db = pg.database("backend").await;
        let mut heya = Service::new(binary, "HEYA_DATABASE_URL", db.url());
        heya.settings.extend([
            ("HEYA_METADATA_URL", origin.clone()),
            ("HEYA_METADATA_TOKEN", token.clone()),
        ]);
        heya.cli(&["migrate"]).await;
        heya.cli(&["metadata", "sync"]).await;
        backend = Some((heya, db));
    }
    let check = Check {
        service: &service,
        db,
        stub: &stub,
        backend,
        api,
        token,
        origin,
    };
    let worker = service.start("worker").await;
    let collection = check.fetch("collection", "tmdb", "1").await;
    let album = check
        .fetch("release_group", "musicbrainz", &mbid(31).to_string())
        .await;
    let tv = check.fetch("tv", "tmdb", "41").await;
    let anime = check.fetch("anime", "tmdb", "42").await;
    worker.stop().await;
    let first = check
        .open_children(&[
            Child::new(&collection, "movie", "tmdb", "21"),
            Child::new(&album, "release", "musicbrainz", &mbid(32).to_string()),
            Child::new(&tv, "season", "tmdb_order", "41/1"),
            Child::new(&anime, "anime_season", "tmdb_order", "42/1"),
        ])
        .await;
    check
        .open_children(&[
            Child::new(&first[1], "recording", "musicbrainz", &mbid(33).to_string()),
            Child::new(&first[2], "episode", "tmdb_order", "41/1/1"),
            Child::new(&first[3], "anime_episode", "tmdb_order", "42/1/1"),
        ])
        .await;
    directories(&check).await;
    running.stop().await;
}

async fn directories(check: &Check<'_>) {
    for number in [75, 76] {
        check.stub.reply(number,200,json!({"title":format!("Part {number}"),"belongs_to_collection":{"id":150,"name":"Fixture Collection","poster_path":"/box.jpg"},"credits":{
            "cast":[{"id":12,"name":"Dr. Example","profile_path":"/portrait.jpg"}],
            "crew":[{"id":12,"name":"Dr. Example","job":"Writer"},{"id":13,"name":"Crew Only","job":"Director"}]
        }}));
    }
    check.stub.document(
        "/3/collection/150",
        json!({"id":150,"name":"Fixture Collection","parts":[]}),
    );
    check.stub.document(
        "/3/person/12",
        json!({"id":12,"name":"Dr. Example","profile_path":"/portrait.jpg"}),
    );
    let worker = check.service.start("worker").await;
    let parent = check.fetch("movie", "tmdb", "75").await;
    check.fetch("movie", "tmdb", "76").await;
    worker.stop().await;
    let person = Child::new(&parent, "person", "tmdb", "12");
    let collection = Child::new(&parent, "collection", "tmdb", "150");
    let person_id = check.claim(&person).await;
    let collection_id = check.claim(&collection).await;
    let directory = async |query: &str| {
        check
            .api
            .get(&format!("/catalog?{query}"), 200)
            .await
            .text()
            .to_owned()
    };
    let tiles = || async {
        for (query, id) in [
            ("group=people", person_id),
            ("group=collections", collection_id),
        ] {
            assert_eq!(
                directory(query)
                    .await
                    .matches(&format!("class=\"tile\" href=\"/catalog/{id}\""))
                    .count(),
                1
            );
        }
    };
    let before = check.stub.paths();
    tiles().await;
    assert!(directory("group=people").await.contains("Crew Only"));
    assert!(!directory("q=crew+only").await.contains("Crew Only"));
    assert!(directory("q=dr+example").await.contains("Dr. Example"));
    assert!(
        directory("group=collections&q=fixture")
            .await
            .contains("Fixture Collection")
    );
    assert_eq!(
        check.get("/catalog/suggest?q=dr+example", 200).await["results"][0]["href"],
        format!("/catalog/{person_id}")
    );
    assert_eq!(check.stub.paths(), before);
    check.open_children(&[person, collection]).await;
    tiles().await;
    assert_eq!(check.stub.count("/3/person/12"), 1);
    assert_eq!(check.stub.count("/3/collection/150"), 1);
    assert_eq!(check.stub.count("/3/person/13"), 0);
    assert_eq!(check.db.sql("SELECT count(*) FROM lookup_extra").await, "0");
}
