use std::collections::{BTreeMap, BTreeSet, HashMap};

use reqwest::{Method, header};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Reply, Service, eventually};

#[path = "catalog_audio.rs"]
mod audio;
#[path = "catalog_pages.rs"]
mod pages;
#[path = "catalog_sync.rs"]
mod sync;
#[path = "catalog_video.rs"]
mod video;

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}
fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

async fn baseline(service: &Service, db: &Database<'_>) {
    service.cli(&["migrate"]).await;
    let versions = sqlx::migrate!("./migrations")
        .iter()
        .map(|migration| migration.version.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for (query, expected) in [
        ("SELECT service FROM service_identity", "heya-metadata"),
        (
            "SELECT version FROM _sqlx_migrations WHERE success ORDER BY version",
            versions.as_str(),
        ),
        (
            "SELECT convalidated FROM pg_constraint WHERE conrelid='source_record'::regclass AND conname='valid_continuation'",
            "t",
        ),
        (
            "SELECT count(*) FROM task_schedule WHERE next_run IS NOT NULL",
            "1",
        ),
        ("SELECT count(*) FROM archive_pending", "0"),
        (
            "SELECT relpersistence FROM pg_class WHERE oid='deezer_preview'::regclass",
            "u",
        ),
        ("SELECT to_regclass('projection_search') IS NOT NULL", "t"),
        ("SELECT titles FROM anidb_title_sync", "0"),
        ("SELECT count(*) FROM providers", "24"),
        (
            "SELECT interval_ms,slots FROM providers WHERE provider='tmdb'",
            "500|2",
        ),
        ("SELECT count(*) FROM projection", "0"),
        ("SELECT head FROM stream", "0"),
        ("SELECT count(*) FROM river_job", "0"),
        ("SELECT count(*) FROM discography_decision", "0"),
        (
            "SELECT relpersistence FROM pg_class WHERE oid='fingerprint_input'::regclass",
            "u",
        ),
    ] {
        assert_eq!(db.sql(query).await, expected, "{query}");
    }
    let stream = db.sql("SELECT id FROM stream").await;
    service.cli(&["migrate"]).await;
    assert_eq!(db.sql("SELECT id FROM stream").await, stream);
    assert_eq!(db.sql("SELECT count(*) FROM providers").await, "24");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn fresh_schema_and_catalog_seed() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    baseline(&service, &db).await;
    let artist = "/artist/987654";
    let albums = "/artist/987654/albums";
    stub.document(artist, json!({"id":987654,"name":"Seed artist"}));
    stub.document(
        albums,
        json!({"data":[{"id":987655,"title":"Linked album","artist":{"id":987654}}]}),
    );
    let seed =
        json!({"kind":"artist","scheme":"deezer","ids":["987654"],"sections":["discography"]});
    let mut invalid = seed.clone();
    invalid["ids"] = json!(["0"]);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("seed.json");
    let args = ["catalog", "seed", path.to_str().unwrap()];
    std::fs::write(&path, json!([seed, invalid]).to_string()).unwrap();
    service.cli_result(&args, false).await;
    assert_eq!(
        db.sql("SELECT count(*) FROM source_record WHERE external='987654'")
            .await,
        "0"
    );
    std::fs::write(&path, json!([seed]).to_string()).unwrap();
    let worker = service.start("worker").await;
    for _ in 0..2 {
        assert_eq!(service.json(&args).await, json!({"ready":2}));
    }
    assert_eq!(stub.count(artist), 1);
    assert_eq!(stub.count(albums), 1);
    assert_eq!(stub.count("/album/987655"), 0);
    worker.stop().await;
}

struct Check<'a> {
    service: &'a Service,
    api: Api,
    token: String,
    stub: &'a Movies,
    db: &'a Database<'a>,
}

impl Check<'_> {
    async fn get(&self, path: &str) -> Value {
        self.api.authenticated(&self.token, path, 200).await
    }

    async fn get_etag(&self, path: &str, etag: Option<header::HeaderValue>, code: u16) -> Reply {
        let mut req = self.api.request(Method::GET, path, Some(&self.token));
        if let Some(etag) = etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        self.api.send(req, code).await
    }

    async fn post(&self, path: &str, body: &Value, code: u16) -> Value {
        self.api.post(&self.token, path, body, code).await
    }

    async fn ensure(&self, path: &str, state: &str) -> Value {
        let pending = self.post(path, &json!({}), 202).await;
        self.wait(&pending, state).await
    }

    async fn wait(&self, pending: &Value, state: &str) -> Value {
        assert_eq!(pending["state"], "pending");
        let path = format!("/v1/requests/{}", text(&pending["request_id"]));
        eventually(state, async || {
            let row = self.get(&path).await;
            if matches!(text(&row["state"]), "queued" | "running") {
                None
            } else {
                assert_eq!(row["state"], state, "{row}");
                Some(row)
            }
        })
        .await
    }

    async fn fetch(&self, kind: &str, ids: Value) -> String {
        let evidence = json!({"kind":kind,"ids":ids,"language":"en-US"});
        let pending = self.post("/v1/discoveries", &evidence, 202).await;
        self.wait(&pending, "ready").await;
        let choice = self.post("/v1/discoveries", &evidence, 200).await;
        assert_eq!(choice["state"], "resolved");
        text(&choice["entity_id"]).into()
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn movie_editions_ratings_and_linked_people() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "test"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let check = Check {
        service: &service,
        api: running.api(),
        token,
        stub: &stub,
        db: &db,
    };
    let movie = movies(&check).await;
    relationships(&check, &movie).await;
    let saved = sync::changes(&check, &movie).await;
    worker.stop().await;
    running.stop().await;
    sync::restore(&pg, &db, &check.token, saved).await;
}

async fn reviewed(check: &Check<'_>, movie: &str) {
    for (id, title, year, imdb) in [
        (348, "Alien", 1979, "tt0078748"),
        (679, "Aliens", 1986, "tt0090605"),
        (78, "Blade Runner", 1982, "tt0083658"),
        (14161, "2012", 2009, "tt1190080"),
    ] {
        check.stub.document(
            &format!("/3/movie/{id}"),
            json!({
                "id":id,"title":title,"release_date":year.to_string(),"imdb_id":imdb
            }),
        );
        check.fetch("movie", json!({"tmdb":id.to_string()})).await;
    }
    let episodes: Vec<_> = (1..=3)
        .map(|n| json!({"episode_number":n,"season_number":1,"name":format!("Episode {n}")}))
        .collect();
    check.stub.document(
        "/3/tv/19885/season/1",
        json!({"id":929000,"name":"Sherlock","season_number":1,"episodes":episodes}),
    );
    let season = check.fetch("season", json!({"tmdb_order":"19885/1"})).await;
    let links = check
        .get(&format!("/v1/catalog/{season}/links?relation=episode"))
        .await;
    assert_eq!(rows(&links["links"]).len(), 3);
    for (index, link) in rows(&links["links"]).iter().enumerate() {
        let n = index + 1;
        let order = format!("19885/1/{n}");
        assert_eq!(link["target"]["value"], order);
        check.stub.document(
            &format!("/3/tv/19885/season/1/episode/{n}"),
            json!({
                "id":929000+n,"name":format!("Episode {n}"),"episode_number":n,"season_number":1
            }),
        );
        assert_eq!(
            check.fetch("episode", json!({"tmdb_order":order})).await,
            link["entity_id"]
        );
    }
    check.stub.document(
        "/3/tv/100565",
        json!({"id":100565,"name":"86 EIGHTY-SIX","original_name":"８６―エイティシックス―"}),
    );
    check.fetch("anime", json!({"tmdb":"100565"})).await;
    let before = check.stub.paths();
    let cases: Vec<Value> = serde_json::from_str(include_str!("../fixtures/matches.json")).unwrap();
    for case in cases {
        if case["input"]
            .as_str()
            .is_some_and(|input| input.ends_with(".jpg"))
        {
            assert_eq!(case["expected"], "ignore");
            continue;
        }
        let evidence = Value::Object(
            case.as_object()
                .unwrap()
                .iter()
                .filter(|(key, _)| matches!(key.as_str(), "kind" | "ids" | "query" | "year"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let result = check.post("/v1/discoveries", &evidence, 200).await;
        assert_eq!(
            result,
            check
                .service
                .json(&["catalog", "discover", &evidence.to_string()])
                .await
        );
        if result["state"] == "resolved" {
            let record = check
                .get(&format!("/v1/catalog/{}", text(&result["entity_id"])))
                .await;
            assert_eq!(case["expected"], "match", "{case}");
            assert_eq!(record["record"]["title"], case["title"], "{case}");
            assert_ne!(record["record"]["title"], case["wrong"], "{case}");
        } else {
            assert_eq!(result["state"], case["expected"], "{case}");
        }
    }
    assert_eq!(check.stub.paths(), before);

    let path = format!("/v1/catalog/{movie}");
    let good = check.get(&path).await;
    check.db.sql("UPDATE source_record SET fresh_until=now() WHERE provider='tmdb' AND external='603' AND language='en-US'").await;
    check
        .stub
        .document("/3/movie/603", json!({"id":603,"title":"Incomplete"}));
    let failed = check.ensure(&format!("{path}/ensure"), "failed").await;
    assert_eq!(failed["error_code"], "incomplete_response");
    let saved = check.get_etag(&path, None, 200).await;
    assert_eq!(saved.json(), good);
    assert_eq!(saved.headers["x-heya-freshness"], "stale");
    let sources = check.get(&format!("{path}/sources")).await;
    assert_eq!(rows(&sources["sources"]).last().unwrap()["fresh"], false);
}

async fn movies(check: &Check<'_>) -> String {
    let mut film: Value =
        serde_json::from_str(include_str!("../fixtures/matrix.source.json")).unwrap();
    for (key, value) in [
        ("vote_average", json!(8.2)),
        ("vote_count", json!(1024)),
        ("overview", json!("A synthetic overview")),
        ("poster_path", json!("/primary.jpg")),
    ] {
        film[key] = value;
    }
    check.stub.json_route("/3/movie/603", move |url| {
        let mut body = film.clone();
        if url
            .query_pairs()
            .any(|(key, value)| key == "language" && value == "da-DK")
        {
            body["overview"] = json!("Dansk tekst");
        }
        body
    });
    let mut ratings = json!({"Response":"True","imdbID":"tt0133093","Type":"movie","imdbVotes":"1,234","Ratings":[
        {"Source":"Internet Movie Database","Value":"8.7/10"},{"Source":"Rotten Tomatoes","Value":"83%"}
    ]});
    check.stub.document("/omdb", ratings.clone());
    let movie = check
        .fetch("movie", json!({"tmdb":"603","imdb":"tt0133093"}))
        .await;
    let url = format!("/v1/catalog/{movie}");
    let d = "/v1/discoveries";
    assert_eq!(
        check
            .post(d, &json!({"kind":"movie","ids":{"imdb":"tt0133093"}}), 200)
            .await["entity_id"],
        movie
    );
    assert_eq!(
        check
            .post(
                d,
                &json!({"kind":"movie","ids":{"tmdb":"603","imdb":"tt0078748"}}),
                200
            )
            .await["state"],
        "needs_selection"
    );
    // A revision is the number of the change that last touched the record.
    assert!(check.get(&url).await["revision"].as_i64().unwrap() > 0);
    assert_eq!(
        check.get("/v1/movies/tmdb/603").await["movie"]["title"],
        "The Matrix"
    );
    let rating = format!("{url}/ensure?section=ratings");
    check.ensure(&rating, "ready").await;
    let detail = check.get_etag(&url, None, 200).await;
    let before = detail.json();
    assert_eq!(before["revision"], 2);
    let record = &before["record"];
    verify_movie(record);
    assert_eq!(check.get("/v1/search?q=matrix").await[0]["id"], movie);
    assert_eq!(
        check.service.json(&["catalog", "get", &movie]).await,
        before
    );
    let sources = format!("{url}/sources");
    assert_eq!(
        check.service.json(&["catalog", "explain", &movie]).await,
        check.get(&sources).await
    );
    check
        .ensure(&format!("{url}/ensure?language=da-DK"), "ready")
        .await;
    let da = check.get(&format!("{url}?language=da-DK")).await;
    assert_eq!(da["record"]["overview"], "Dansk tekst");
    assert_eq!(da["record"]["id"], movie);
    assert_eq!(da["record"]["ratings"], record["ratings"]);
    let expanded = check
        .get_etag(&url, Some(detail.headers[header::ETAG].clone()), 200)
        .await;
    let edition = expanded.json();
    assert_eq!(edition["record"], before["record"]);
    assert_eq!(edition["revision"], 3);
    let locales = |body: &Value| {
        rows(&body["available_languages"])
            .iter()
            .map(|locale| text(locale).to_owned())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        &locales(&edition) - &locales(&before),
        BTreeSet::from(["da-DK".to_owned()])
    );
    assert_eq!(
        check
            .post(&format!("{rating}&language=da-DK"), &json!({}), 200)
            .await["state"],
        "resolved"
    );
    assert_eq!(check.stub.count("/omdb"), 1);
    let expire =
        "UPDATE source_record SET fresh_until=now()-interval '1 day' WHERE provider='omdb'";
    check.db.sql(expire).await;
    let mut wrong = ratings.clone();
    wrong["imdbID"] = json!("tt0000000");
    check.stub.document("/omdb", wrong);
    assert_eq!(
        check.ensure(&rating, "failed").await["error_code"],
        "invalid_response"
    );
    assert_eq!(check.get(&sources).await["sources"][0]["state"], "failed");
    assert_eq!(
        check.post(&rating, &json!({}), 409).await["code"],
        "operator_retry_required"
    );
    ratings["Ratings"].as_array_mut().unwrap().reverse();
    check.stub.document("/omdb", ratings.clone());
    check
        .service
        .cli(&["catalog", "retry", &movie, "--section", "ratings"])
        .await;
    eventually("rating retry", async || {
        (check.get(&sources).await["sources"][0]["state"] == "ready").then_some(())
    })
    .await;
    let stable = check.get(&url).await;
    check.service.cli(&["catalog", "rebuild", &movie]).await;
    assert_eq!(stable, check.get(&url).await);
    assert!(
        check
            .get_etag(&url, Some(expanded.headers[header::ETAG].clone()), 304)
            .await
            .body
            .is_empty()
    );
    ratings["Ratings"][0]["Value"] = json!("97%");
    check.stub.document("/omdb", ratings);
    check.db.sql(expire).await;
    check.ensure(&rating, "ready").await;
    assert_eq!(
        check.get(&url).await["revision"].as_u64().unwrap(),
        stable["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        check.stub.paths(),
        HashMap::from([("/3/movie/603".into(), 2), ("/omdb".into(), 4)])
    );
    movie
}

fn verify_movie(record: &Value) {
    assert_eq!(record["detail"]["kind"], "movie");
    assert_eq!(record["date"], "1999-03-31");
    let film = &record["detail"]["data"];
    for (key, value) in [
        ("budget", json!(63000000)),
        ("revenue", json!(463517383)),
        ("runtime", json!(136)),
        ("status", json!("Released")),
        ("animation", json!(false)),
        ("languages", json!(["en"])),
    ] {
        assert_eq!(film[key], value);
    }
    assert!(rows(&film["countries"]).contains(&json!("US")));
    assert!(
        rows(&film["releases"])
            .iter()
            .any(|row| row["certification"] == "14A")
    );
    assert!(rows(&record["genres"]).contains(&json!("Action")));
    assert!(rows(&record["aliases"]).contains(&json!("Matrix")));
    assert!(
        rows(&record["artwork"])
            .iter()
            .all(|row| text(&row["id"]).len() == 64 && row["source"] == "tmdb")
    );
    assert!(record["counts"]["studio"].as_u64().unwrap() >= 1);
    assert_eq!(record["counts"]["crew"], 1);
    assert_eq!(record["counts"]["collection"], 1);
    assert_eq!(record["counts"]["cast"], 2);
    let scales = rows(&record["ratings"])
        .iter()
        .map(|row| (text(&row["system"]), row["scale"].as_f64().unwrap()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        scales,
        BTreeMap::from([
            ("TMDB", 10.0),
            ("Internet Movie Database", 10.0),
            ("Rotten Tomatoes", 100.0)
        ])
    );
    assert_eq!(record["evidence"]["title"]["source"], "tmdb");
}

async fn relationships(check: &Check<'_>, movie: &str) {
    let path = format!("/v1/catalog/{movie}/links?relation=cast&limit=1");
    let first = check.get(&path).await;
    assert_eq!(first["next"], 1);
    assert_eq!(first["links"][0]["character"], "Neo");
    let next = check.get(&format!("{path}&offset=1")).await;
    assert!(next["next"].is_null());
    assert_eq!(next["links"][0]["title"], "Laurence Fishburne");
    assert_eq!(
        check
            .service
            .json(&[
                "catalog",
                "links",
                movie,
                "--relation",
                "cast",
                "--limit",
                "1"
            ])
            .await,
        first
    );
    let existing = text(&first["links"][0]["entity_id"]);
    assert_eq!(check.stub.count("/3/person/6384"), 0);
    check.stub.document(
        "/3/person/6384",
        json!({"id":6384,"name":"Keanu Reeves","imdb_id":"nm0000206","combined_credits":{"cast":[
            {"id":603,"media_type":"movie","title":"The Matrix","character":"Neo"}
        ]}}),
    );
    assert_eq!(
        check.fetch("person", json!({"tmdb":"6384"})).await,
        existing
    );
    assert_eq!(
        check.get(&format!("/v1/catalog/{existing}/links")).await["links"][0]["entity_id"],
        movie
    );
    check.stub.document(
        "/3/person/3036",
        serde_json::from_str(include_str!("../fixtures/person-3036.synthetic.json")).unwrap(),
    );
    let person = check.fetch("person", json!({"tmdb":"3036"})).await;
    let detail = check.get(&format!("/v1/catalog/{person}")).await["record"].take();
    assert_eq!(detail["ids"]["imdb"], "nm9999999");
    assert!(text(&detail["overview"]).starts_with("Synthetic biography"));
    assert_eq!(detail["date"], "1966-06");
    assert_eq!(detail["detail"]["data"]["popularity"].as_f64(), Some(0.0));
    assert_eq!(detail["aliases"], json!(["Synthetic Alias"]));
    assert_eq!(rows(&detail["artwork"]).len(), 2);
    check
        .service
        .cli(&[
            "catalog",
            "correct",
            "reject",
            &person,
            "--target",
            existing,
            "--actor",
            "fixture",
            "--reason",
            "different people",
        ])
        .await;
    check
        .service
        .cli_result(
            &[
                "catalog",
                "correct",
                "merge",
                &person,
                "--target",
                existing,
                "--actor",
                "fixture",
                "--reason",
                "collision",
            ],
            false,
        )
        .await;
    assert_eq!(
        check.db.sql("SELECT count(*) FROM identity_decision").await,
        "1"
    );
    check.stub.document(
        "/3/search/movie",
        serde_json::from_str(include_str!("../fixtures/matrix.search.source.json")).unwrap(),
    );
    let query = json!({"kind":"movie","query":"The Matrix","upstream":true});
    let pending = check.post("/v1/discoveries", &query, 202).await;
    check.wait(&pending, "ready").await;
    let choices = check.post("/v1/discoveries", &query, 200).await;
    assert_eq!(choices["state"], "needs_selection");
    assert_eq!(rows(&choices["candidates"]).len(), 3);
    let token = json!({"candidate":choices["candidates"][0]["candidate"]});
    let other = check
        .service
        .cli(&["client", "add", "candidate-check"])
        .await;
    check.api.post(&other, "/v1/resolutions", &token, 404).await;
    assert_eq!(
        check.post("/v1/resolutions", &token, 200).await["entity_id"],
        movie
    );
    check
        .db
        .sql("UPDATE candidate SET expires=now()-interval '1 second'")
        .await;
    check.post("/v1/resolutions", &token, 404).await;
    check.stub.document("/3/collection/2344",json!({"id":2344,"name":"The Matrix Collection","parts":[{"id":603,"title":"The Matrix"},{"id":604,"title":"Another film"}]}));
    let collection = check.fetch("collection", json!({"tmdb":"2344"})).await;
    let members = check
        .get(&format!(
            "/v1/catalog/{collection}/links?relation=member&limit=1"
        ))
        .await;
    assert_eq!(members["next"], 1);
    assert_eq!(members["links"][0]["entity_id"], movie);
    assert_eq!(check.stub.count("/3/movie/604"), 0);
    assert_eq!(check.stub.count("/3/movie/603"), 2);
}
