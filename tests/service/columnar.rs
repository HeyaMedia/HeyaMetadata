use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::Client;
use serde_json::json;
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Container, Postgres, Service, eventually};

#[path = "search_ch.rs"]
mod search;

pub(super) struct ClickHouse {
    _container: Container,
    origin: String,
    password: String,
    client: Client,
}

impl ClickHouse {
    pub(super) async fn start() -> Self {
        let password = Uuid::new_v4().simple().to_string();
        let container = Container::start(
            "clickhouse/clickhouse-server:26.8.34.13-alpine",
            &[
                "--memory",
                "3g",
                "--cpus",
                "3",
                "--tmpfs",
                "/var/lib/clickhouse:size=1g",
                "--tmpfs",
                "/var/log/clickhouse-server:size=64m",
                "-p",
                "127.0.0.1::8123",
            ],
            ("CLICKHOUSE_PASSWORD", &password),
        )
        .await;
        let origin = format!("http://{}", container.binding("8123/tcp").await);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let db = Self {
            _container: container,
            origin,
            password,
            client,
        };
        eventually("ClickHouse readiness", async || {
            match db
                .client
                .post(&db.origin)
                .header("x-clickhouse-key", &db.password)
                .body("SELECT 1")
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {
                    (response.text().await.unwrap().trim() == "1").then_some(())
                }
                _ => None,
            }
        })
        .await;
        db
    }

    pub(super) fn service(&self, postgres_url: String, database: &str) -> Service {
        let mut service = Service::metadata(postgres_url);
        service.settings.extend([
            ("HEYA_METADATA_CLICKHOUSE_URL", self.origin.clone()),
            ("HEYA_METADATA_CLICKHOUSE_PASSWORD", self.password.clone()),
            ("HEYA_METADATA_MUSICBRAINZ_STORAGE", "clickhouse".into()),
            ("HEYA_METADATA_CLICKHOUSE_DATABASE", database.into()),
            ("HEYA_METADATA_CATALOG_STORAGE", "clickhouse".into()),
        ]);
        service
    }

    pub(super) async fn sql(&self, query: &str) -> String {
        let response = self
            .client
            .post(&self.origin)
            .header("x-clickhouse-key", &self.password)
            .body(query.to_owned())
            .send()
            .await
            .expect("ClickHouse request");
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "ClickHouse {status}: {body}");
        body.trim().to_owned()
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable ClickHouse and PostgreSQL"]
async fn linked_records_share_one_request() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("linked_test").await;
    let ch = ClickHouse::start().await;
    ch.sql("CREATE DATABASE linked_test").await;
    super::linked::check_linked(&pg, &db, ch.service(db.url(), "linked_test"), true).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable ClickHouse and PostgreSQL"]
async fn provider_storage() {
    let pg = Postgres::start("512m").await;
    let db = pg.database("source_test").await;
    let ch = ClickHouse::start().await;
    ch.sql("CREATE DATABASE source_test").await;
    let fixture = Movies::start().await;
    let movie = json!({
        "title": "Synthetic", "original_language": "en",
        "translations": {"translations": [{"iso_639_1": "da", "iso_3166_1": "DK",
            "data": {"title": "Dansk", "overview": "En film."}}]}
    });
    fixture.reply(77, 200, movie);
    fixture.document(
        "/3/tv/1200",
        serde_json::from_str(include_str!("../fixtures/series-1200.synthetic.json")).unwrap(),
    );
    let mut service = ch.service(db.url(), "source_test");
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    service.cli(&["archive", "enable"]).await;
    let token = service.cli(&["client", "add", "source-test"]).await;

    let work = tempfile::tempdir().unwrap();
    let titles = work.path().join("titles.xml");
    let original_titles = r#"<animetitles><anime aid="16000"><title type="main" xml:lang="en">Expedition</title>
          <title type="official" xml:lang="ja">探検</title></anime></animetitles>"#;
    fs::write(&titles, original_titles).unwrap();
    let sync = [
        "catalog",
        "sync-anime-titles",
        "--file",
        titles.to_str().unwrap(),
    ];
    service.cli(&sync).await;
    service.cli(&sync).await;
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = server.api();
    let film = api.discover(&token, "movie", "77").await;
    let anime = api.discover(&token, "anime", "1200").await;
    let legacy = api.authenticated(&token, "/v1/movies/tmdb/77", 200).await;
    worker.stop().await;
    server.stop().await;

    let cours = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cours.json");
    let mappings = [
        "catalog",
        "import",
        &anime,
        "anime_lists",
        cours.to_str().unwrap(),
    ];
    service.cli(&mappings).await;
    assert_eq!(
        db.sql("SELECT catalog_storage FROM service_identity").await,
        "clickhouse"
    );
    assert!(
        service
            .cli(&["archive", "verify"])
            .await
            .contains("Verified 3")
    );
    assert_eq!(
        db.sql(
            "SELECT count(*) FROM source_record WHERE archive_id IS NULL
        OR coalesce(facts,document) ?| ARRAY['title','titles','detail','links','descriptions']
        OR (kind='movie' AND (document<>'{}' OR movie_sha IS NULL))"
        )
        .await,
        "0"
    );
    assert_eq!(
        db.sql("SELECT count(*) FROM imported_source WHERE archive_id IS NULL OR facts ? 'detail'")
            .await,
        "0"
    );
    assert_eq!(db.sql("SELECT count(*) FROM anidb_title").await, "0");
    assert_eq!(
        ch.sql("SELECT count() FROM source_test.heya_movie FINAL")
            .await,
        "1"
    );
    assert_eq!(
        ch.sql("SELECT count() FROM source_test.heya_anidb_title")
            .await,
        "2"
    );
    assert_eq!(
        ch.sql("SELECT count() FROM source_test.heya_evidence FINAL")
            .await,
        "3"
    );
    let choices = service.json(&["catalog", "anime-titles", "探検"]).await;
    assert_eq!(choices[0]["title"], "Expedition");
    assert_eq!(choices[0]["series"], json!([anime]));
    for entity in [&film, &anime] {
        service.cli(&["catalog", "rebuild", entity]).await;
    }
    service.cli(&mappings).await;
    assert_eq!(db.sql("SELECT revision FROM imported_source").await, "1");
    let entry = work.path().join("entry.xml");
    fs::write(&entry, r#"<anime id="16000"><type>TV Series</type><titles><title type="main">One</title></titles></anime>"#).unwrap();
    service
        .cli(&[
            "catalog",
            "import",
            &anime,
            "anidb",
            entry.to_str().unwrap(),
        ])
        .await;
    assert_eq!(db.sql("SELECT facts='{}' AND archive_id IS NOT NULL FROM imported_source WHERE provider='anidb'").await, "t");
    fs::write(
        &titles,
        original_titles.replace("Expedition", "New expedition"),
    )
    .unwrap();
    service.cli(&sync).await;
    assert_eq!(
        service.json(&["catalog", "anime-titles", "探検"]).await[0]["title"],
        "New expedition"
    );
    fs::write(&titles, "<animetitles>").unwrap();
    service.cli_result(&sync, false).await;

    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = server.api();
    assert_eq!(
        api.authenticated(&token, "/v1/movies/tmdb/77", 200).await,
        legacy
    );
    let film_path = format!("/v1/catalog/{film}");
    assert_eq!(
        api.authenticated(&token, &format!("{film_path}?language=da"), 200)
            .await["record"]["title"],
        "Dansk"
    );
    assert_eq!(
        api.authenticated(&token, &format!("{film_path}/sources"), 200)
            .await["sources"][0]["observed_title"],
        "Synthetic"
    );
    assert_eq!(
        api.authenticated(
            &token,
            &format!("/v1/catalog/{anime}/links?relation=cour"),
            200
        )
        .await["links"][1]["external_ids"]["anilist"],
        "12001"
    );
    db.sql("UPDATE source_record SET fresh_until=now() WHERE kind='movie'")
        .await;
    let receipt = api
        .post(&token, "/v1/movies/tmdb/77/ensure", &json!({}), 202)
        .await;
    api.wait_ready(&token, &receipt).await;
    assert_eq!(
        api.authenticated(&token, "/v1/movies/tmdb/77", 200).await,
        legacy
    );
    assert_eq!(
        ch.sql("SELECT count() FROM source_test.heya_movie FINAL")
            .await,
        "1"
    );
    fixture.reply(78, 200, json!({"title": "New", "original_language": "en"}));
    let second = api.discover(&token, "movie", "78").await;
    assert_eq!(
        api.authenticated(&token, "/v1/movies/tmdb/78", 200).await["movie"]["title"],
        "New"
    );
    let observation = service.json(&["archive", "evidence", &second]).await[0]["body"].take();
    assert_eq!(observation["title"], "New");
    assert_eq!(
        service
            .json(&["archive", "get", "tmdb", &second, "--normalized"])
            .await,
        observation
    );
    assert_eq!(
        db.sql(
            "SELECT movie_sha IS NOT NULL AND document='{}' FROM source_record WHERE external='78'"
        )
        .await,
        "t"
    );
    fixture.reply(
        78,
        200,
        json!({"title": "Updated", "original_language": "en"}),
    );
    db.sql("UPDATE source_record SET fresh_until=now() WHERE external='78'")
        .await;
    let receipt = api
        .post(&token, "/v1/movies/tmdb/78/ensure", &json!({}), 202)
        .await;
    api.wait_ready(&token, &receipt).await;
    let changed = api.authenticated(&token, "/v1/movies/tmdb/78", 200).await;
    assert_eq!(changed["revision"], 2);
    assert_eq!(changed["movie"]["title"], "Updated");
    assert_eq!(
        api.authenticated(&token, &format!("/v1/catalog/{second}"), 200)
            .await["record"]["title"],
        "Updated"
    );
    worker.stop().await;
    server.stop().await;

    service
        .settings
        .insert("HEYA_METADATA_CLICKHOUSE_URL", "http://127.0.0.1:1".into());
    service.cli_result(&["movie", "get", "77"], false).await;
    service
        .cli_result(&["catalog", "rebuild", &film], false)
        .await;
    service
        .settings
        .insert("HEYA_METADATA_CLICKHOUSE_URL", ch.origin.clone());
    assert_eq!(service.json(&["movie", "get", "77"]).await, legacy);
    for (table, field, condition) in [
        ("source_record", "archive_sha", "external='77'"),
        ("source_record", "movie_sha", "external='77'"),
        ("imported_source", "archive_sha", "provider='anidb'"),
        ("anidb_title_sync", "archive_sha", "true"),
    ] {
        let sha = db
            .sql(&format!(
                "SELECT encode({field},'hex') FROM {table} WHERE {condition}"
            ))
            .await;
        assert!(sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
        db.sql(&format!(
            "UPDATE {table} SET {field}=sha256('wrong'::bytea) WHERE {condition}"
        ))
        .await;
        service.cli_result(&["archive", "verify"], false).await;
        assert_eq!(
            db.sql("SELECT count(*) FROM source_record WHERE archive_id IS NULL")
                .await,
            "0"
        );
        db.sql(&format!(
            "UPDATE {table} SET {field}=decode('{sha}','hex') WHERE {condition}"
        ))
        .await;
    }
    assert!(
        service
            .cli(&["archive", "verify"])
            .await
            .contains("Verified 5")
    );
}
