use std::path::PathBuf;

use reqwest::{Method, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Reply, Service, eventually};

const LOOKUPS: &str = "/v1/lookups";
const JOBS: &str = "SELECT count(*) FROM source_record";
const ARTIST: Uuid = Uuid::from_u128(0x00000000_0000_4000_8000_000000000011);
const ARTIST_PAGE: &str = "https://www.deezer.com/artist/1234";

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn intent(evidence: Value, sections: &[&str]) -> Value {
    json!({"key":Uuid::new_v4(),"evidence":evidence,"sections":sections})
}

struct Installation {
    api: Api,
    token: String,
}

impl Installation {
    async fn get(&self, path: &str, status: u16) -> Value {
        self.api.authenticated(&self.token, path, status).await
    }

    async fn submit(&self, intent: &Value, status: u16) -> Reply {
        self.api
            .send(
                self.api
                    .request(Method::POST, LOOKUPS, Some(&self.token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(intent.to_string()),
                status,
            )
            .await
    }

    async fn outcome(&self, lookup: &Value, state: &str) -> Value {
        let path = format!("{LOOKUPS}/{}", text(&lookup["request_id"]));
        eventually(state, async || {
            let row = self.get(&path, 200).await;
            if row["state"] == "pending" {
                None
            } else {
                assert_eq!(row["state"], state, "{row}");
                Some(row)
            }
        })
        .await
    }

    async fn ensure(&self, path: &str) {
        let pending = self.api.post(&self.token, path, &json!({}), 202).await;
        self.api.wait_ready(&self.token, &pending).await;
    }
}

struct Backend<'a> {
    service: Service,
    db: Database<'a>,
    pool: PgPool,
    token: String,
    _cache: tempfile::TempDir,
}

impl Backend<'_> {
    async fn cli(&self, args: &[&str]) -> Value {
        let args = std::iter::once("metadata")
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        self.service.json(&args).await
    }

    async fn cached(&self, name: &str) -> Value {
        self.cli(&["cached", name]).await
    }

    async fn queue(&self, name: &str, evidence: &Value) -> Value {
        self.cli(&["enqueue", name, &evidence.to_string()]).await
    }

    async fn sync(&self) -> Value {
        self.cli(&["sync"]).await
    }

    async fn series(&self, key: &str, title: &str, claim: Option<(&str, &str)>) -> String {
        let id: Uuid = sqlx::query_scalar("WITH library AS (
            INSERT INTO libraries(name,kind) VALUES('fixture shows','tv')
            ON CONFLICT(name) DO UPDATE SET name=excluded.name RETURNING id
          ), config AS (INSERT INTO libraries_config(library_id,key,value)
            SELECT id,'metadata_lookups','true' FROM library ON CONFLICT DO NOTHING),
          item AS (INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,search_terms)
            SELECT id,$1,'series',$2,lower($2),$2,lower($2) FROM library RETURNING id),
          series AS (INSERT INTO tv_series(id) SELECT id FROM item)
          SELECT id FROM item").bind(key).bind(title).fetch_one(&self.pool).await.unwrap();
        if let Some((scheme, value)) = claim {
            sqlx::query("INSERT INTO entities_details(entity_id,key,value) VALUES($1,$2,$3)")
                .bind(id)
                .bind(scheme)
                .bind(value)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        id.to_string()
    }

    async fn state(&self, id: &str, state: &str) -> Value {
        eventually(state, async || {
            self.sync().await;
            let row = self.cached(id).await;
            (row["state"] == state).then_some(row)
        })
        .await
    }
}

struct Metadata<'a> {
    service: &'a Service,
    db: &'a Database<'a>,
    stub: &'a Movies,
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn private_lookup_streams_and_cross_service_recovery() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let a = Installation {
        api: running.api(),
        token: service.cli(&["client", "add", "left"]).await,
    };
    let b = Installation {
        api: running.api(),
        token: service.cli(&["client", "add", "right"]).await,
    };
    let mut backend = None;
    if let Some(binary) = std::env::var_os("HEYA_TEST_BACKEND") {
        let binary = PathBuf::from(binary)
            .canonicalize()
            .expect("HEYA_TEST_BACKEND binary");
        let db = pg.database("backend").await;
        let mut heya = Service::new(binary, "HEYA_DATABASE_URL", db.url());
        let origin = a
            .api
            .get("/health/live", 200)
            .await
            .url
            .origin()
            .ascii_serialization();
        let token = service.cli(&["client", "add", "heya"]).await;
        let cache = tempfile::tempdir().unwrap();
        heya.settings.insert("HEYA_METADATA_URL", origin);
        heya.settings.insert("HEYA_METADATA_TOKEN", token.clone());
        heya.settings
            .insert("HEYA_DATA_DIR", cache.path().to_str().unwrap().to_owned());
        heya.cli(&["migrate"]).await;
        let pool = PgPool::connect(&db.url()).await.unwrap();
        backend = Some(Backend {
            service: heya,
            db,
            pool,
            token,
            _cache: cache,
        });
    }
    let metadata = Metadata {
        service: &service,
        db: &db,
        stub: &stub,
    };
    private_flow(&metadata, &a, &b).await;
    if let Some(backend) = &backend {
        local_flow(&metadata, &a, backend).await;
    }
    running.stop().await;
}

async fn validate_cursor(a: &Installation, b: &Installation) -> Uuid {
    let first = a.get("/v1/completions", 200).await;
    let second = b.get("/v1/completions", 200).await;
    assert_eq!(first["head"], 0);
    assert_ne!(first["stream_id"], second["stream_id"]);
    a.get(
        &format!("/v1/completions?stream_id={}", text(&second["stream_id"])),
        409,
    )
    .await;
    let changes = a.get("/v1/changes", 200).await;
    for (feed, own, foreign) in [
        ("changes", &changes, &first),
        ("completions", &first, &changes),
    ] {
        let base = format!("/v1/{feed}");
        for invalid in ["after=1", "limit=0", "limit=501", "after=-1"] {
            assert_eq!(
                a.get(&format!("{base}?{invalid}"), 400).await["code"],
                "invalid_parameters"
            );
        }
        assert_eq!(
            a.get(
                &format!("{base}?stream_id={}", text(&foreign["stream_id"])),
                409
            )
            .await["code"],
            "reset_cursor"
        );
        assert_eq!(
            a.get(
                &format!("{base}?stream_id={}&after=1", text(&own["stream_id"])),
                409
            )
            .await["code"],
            "reset_cursor"
        );
    }
    Uuid::parse_str(text(&first["stream_id"])).unwrap()
}

fn artist_routes(stub: &Movies) {
    stub.document(
        "/artist/1234",
        json!({"id":1234,"name":"First store","nb_fan":22}),
    );
    stub.json_route("/ws/2/url", |url| {
        let q = url
            .query_pairs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(q["resource"], ARTIST_PAGE);
        assert_eq!(q["inc"], "artist-rels");
        json!({"resource":ARTIST_PAGE,"relations":[{"artist":{"name":"Artist","id":ARTIST}}]})
    });
    stub.document(
        &format!("/ws/2/artist/{ARTIST}"),
        json!({"id":ARTIST,"name":"Artist","type":"Person","relations":[
            {"type":"streaming","url":{"resource":ARTIST_PAGE}},
            {"type":"streaming","url":{"resource":"https://music.apple.com/jp/artist/789"}}
        ]}),
    );
    stub.document("/lookup",json!({"results":[{"wrapperType":"artist","artistId":789,"artistName":"Artist"},
        {"wrapperType":"collection","artistId":789,"collectionId":787,"collectionName":"An album"}]}));
}

async fn private_flow(metadata: &Metadata<'_>, a: &Installation, b: &Installation) {
    let Metadata { service, db, stub } = metadata;
    let stream = validate_cursor(a, b).await;
    db.sql("UPDATE provider_gate SET next_start=now()+interval '20 minutes' WHERE provider='musicbrainz'").await;
    artist_routes(stub);
    let evidence = json!({"kind":"artist","ids":{"deezer":"1234"}});
    let request = intent(evidence.clone(), &["musicbrainz", "apple"]);
    let left = a.submit(&request, 202).await;
    let location = left.headers[header::LOCATION].to_str().unwrap();
    let receipt = left.json();
    assert_eq!(
        location,
        format!("{LOOKUPS}/{}", text(&receipt["request_id"]))
    );
    assert_eq!(left.headers[header::RETRY_AFTER], "2");
    assert_eq!(a.submit(&request, 202).await.json(), receipt);
    b.get(location, 404).await;
    let right = b.submit(&request, 202).await.json();
    assert_ne!(receipt, right);
    let mut conflicting = request.clone();
    conflicting["sections"] = json!([]);
    a.submit(&conflicting, 409).await;
    assert_eq!(db.sql(JOBS).await, "1");
    let first_worker = service.start("worker").await;
    let second_worker = service.start("worker").await;
    let answer = a.outcome(&receipt, "ready").await;
    let uid = &answer["entity_id"];
    assert_eq!(&b.outcome(&right, "ready").await["entity_id"], uid);
    let url = format!("/v1/catalog/{}", text(uid));
    assert_eq!(a.get(&url, 200).await["revision"], 1);
    assert_eq!(stub.count("/artist/1234"), 1);
    for (client, ticket) in [(a, &receipt), (b, &right)] {
        let mine = client.get("/v1/completions", 200).await;
        assert_eq!(mine["head"], 1);
        assert_eq!(mine["next"], 1);
        let mut own = answer.clone();
        own["request_id"] = ticket["request_id"].clone();
        assert_eq!(mine["completions"], json!([{"seq":1,"result":own}]));
    }
    assert_eq!(a.submit(&request, 200).await.json(), answer);
    let memo = a.submit(&intent(evidence, &[]), 200).await;
    assert_eq!(&memo.json()["entity_id"], uid);
    assert_eq!(memo.headers[header::LOCATION].to_str().unwrap(), url);
    assert_eq!(stub.count("/ws/2/url"), 0);
    assert_eq!(a.get("/v1/changes", 200).await["head"], 1);
    db.sql("UPDATE provider_gate SET next_start=now(),interval_ms=10 WHERE provider='musicbrainz'; UPDATE lookup_extra SET due=now() WHERE generation IS NULL").await;
    eventually("artist sections caught up", async || {
        (a.get(&url, 200).await["revision"] == 3).then_some(())
    })
    .await;
    assert_eq!(
        a.get(&url, 200).await["record"]["counts"]["store_release"],
        1
    );
    for path in ["/ws/2/url", "/lookup", &format!("/ws/2/artist/{ARTIST}")] {
        assert_eq!(stub.count(path), 1);
    }
    assert_eq!(a.get("/v1/completions", 200).await["head"], 1);
    let changes = a.get("/v1/changes", 200).await;
    let changes = array(&changes["changes"]);
    assert_eq!(
        changes
            .iter()
            .map(|row| row["revision"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(
        changes
            .iter()
            .all(|row| &row["entity_id"] == uid && row.get("request_id").is_none())
    );
    db.sql("UPDATE source_record SET fresh_until=now() WHERE provider='deezer'")
        .await;
    a.ensure(&format!("{url}/ensure?section=deezer")).await;
    assert_eq!(a.get(&url, 200).await["revision"], 3);
    assert_eq!(a.get("/v1/changes", 200).await["head"], 3);
    assert_eq!(a.get(location, 200).await, answer);
    let more = selection(metadata, a, b).await;
    first_worker.stop().await;
    second_worker.stop().await;
    retention(metadata, a, b, stream, &more).await;
}

async fn selection(metadata: &Metadata<'_>, a: &Installation, b: &Installation) -> Value {
    let stub = metadata.stub;
    stub.document(
        "/3/search/person",
        json!({"results":[{"id":123,"name":"Alex"},{"id":124,"name":"Alex"}]}),
    );
    let pending = a
        .submit(
            &intent(json!({"kind":"person","query":"Alex","upstream":true}), &[]),
            202,
        )
        .await
        .json();
    let decision = a.outcome(&pending, "needs_selection").await;
    assert_eq!(array(&decision["candidates"]).len(), 2);
    assert_eq!(stub.count("/3/person/123"), 0);
    let mut choice = intent(json!({"kind":"person","ids":{}}), &[]);
    choice["candidate"] = decision["candidates"][0]["candidate"].clone();
    b.submit(&choice, 404).await;
    stub.document("/3/person/123", json!({"id":123,"name":"Alex"}));
    let chosen = a
        .outcome(&a.submit(&choice, 202).await.json(), "ready")
        .await;
    assert_eq!(
        a.get(&format!("/v1/catalog/{}", text(&chosen["entity_id"])), 200)
            .await["record"]["ids"]["tmdb"],
        "123"
    );
    assert_eq!(a.submit(&choice, 200).await.json(), chosen);
    stub.document("/3/tv/994", json!({"id":999,"name":"Wrong record"}));
    let wrong = a
        .submit(&intent(json!({"kind":"tv","ids":{"tmdb":"994"}}), &[]), 202)
        .await
        .json();
    assert_eq!(
        a.outcome(&wrong, "failed").await["error_code"],
        "invalid_response"
    );
    let missing = a
        .submit(&intent(json!({"kind":"tv","ids":{"tmdb":"998"}}), &[]), 202)
        .await
        .json();
    a.outcome(&missing, "no_match").await;
    let page = a.get("/v1/completions?limit=2", 200).await;
    assert_eq!(page["head"], 5);
    assert_eq!(page["next"], 2);
    let more = a
        .get(
            &format!(
                "/v1/completions?stream_id={}&after=2",
                text(&page["stream_id"])
            ),
            200,
        )
        .await;
    assert_eq!(
        array(&more["completions"])
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert_eq!(b.get("/v1/completions", 200).await["head"], 1);
    assert_eq!(a.get("/v1/changes", 200).await["head"], 4);
    more
}

async fn retention(
    metadata: &Metadata<'_>,
    a: &Installation,
    b: &Installation,
    stream: Uuid,
    more: &Value,
) {
    let Metadata { service, db, .. } = metadata;
    db.sql(&format!("UPDATE lookup_request SET finished_at=now()-interval '31 days' WHERE client_id=(SELECT client_id FROM completion_stream WHERE id='{stream}') AND seq<=2")).await;
    let worker = service.start("worker").await;
    eventually("private retention floor", async || {
        (db.sql(&format!(
            "SELECT floor FROM completion_stream WHERE id='{stream}'"
        ))
        .await
            == "2")
            .then_some(())
    })
    .await;
    let query = format!("/v1/completions?stream_id={stream}");
    assert_eq!(
        a.get(&format!("{query}&after=1"), 409).await["code"],
        "reset_cursor"
    );
    assert_eq!(&a.get("/v1/completions", 200).await, more);
    assert_eq!(&a.get(&format!("{query}&after=2"), 200).await, more);
    let end = a.get(&format!("{query}&after=5"), 200).await;
    assert_eq!(end["next"], 5);
    assert_eq!(end["head"], 5);
    assert!(array(&end["completions"]).is_empty());
    assert_eq!(
        b.get("/v1/completions", 200).await["completions"][0]["seq"],
        1
    );
    worker.stop().await;
}

async fn local_flow(metadata: &Metadata<'_>, a: &Installation, heya: &Backend<'_>) {
    let Metadata { service, db, stub } = metadata;
    stub.document("/shows/299", json!({"id":299,"name":"Unlinked show"}));
    stub.document("/3/tv/990", json!({"id":990,"name":"Series"}));
    let mut local = Vec::new();
    for key in ["series", "copy", "replacement"] {
        let id = heya
            .series(key, "Unlinked show", Some(("tvmaze", "299")))
            .await;
        assert_eq!(
            heya.queue(&id, &json!({"kind":"tv","ids":{"tvmaze":"299"}}))
                .await["state"],
            "queued"
        );
        local.push(id);
    }
    let miss = heya.series("miss", "Unknown", Some(("tmdb", "997"))).await;
    heya.queue(&miss, &json!({"kind":"tv","ids":{"tmdb":"997"}}))
        .await;
    let worker = heya.service.start("worker").await;
    eventually("all local lookups submitted", async || {
        (heya
            .db
            .sql("SELECT count(*) FROM entity_metadata WHERE match_state='pending'")
            .await
            == "4")
            .then_some(())
    })
    .await;
    worker.crash().await;
    let pending = heya.cached(&local[0]).await;
    assert_ne!(
        pending["request_id"],
        heya.cached(&local[1]).await["request_id"]
    );
    heya.cli(&["edit", &local[0], r#"{"title":"Local title"}"#])
        .await;
    let cursors = "SELECT string_agg(feed_key||':'||stream_key::text,',' ORDER BY feed_key) FROM metadata_sync";
    let old = heya.db.sql(cursors).await;
    let worker = service.start("worker").await;
    eventually("all queued durable lookups completed", async || {
        (db.sql("SELECT count(*) FROM lookup_request WHERE outcome IS NULL")
            .await
            == "0")
            .then_some(())
    })
    .await;
    service.cli(&["catalog", "reset-stream"]).await;
    let original = heya.state(&local[0], "ready").await;
    assert_ne!(heya.db.sql(cursors).await, old);
    let loser = &original["entity_id"];
    for id in &local[1..] {
        assert_eq!(loser, &heya.state(id, "ready").await["entity_id"]);
    }
    assert_eq!(stub.count("/shows/299"), 1);
    assert_eq!(original["snapshot"]["record"]["title"], "Unlinked show");
    heya.state(&miss, "no_match").await;
    local_selection(metadata, a, heya).await;
    local_changes(metadata, a, heya, &local, text(loser)).await;
    local_languages(metadata, a, heya).await;
    let expired = heya
        .series("expired", "Expired", Some(("tmdb", "7788")))
        .await;
    heya.queue(&expired, &json!({"kind":"tv","ids":{"tmdb":"7788"}}))
        .await;
    heya.sync().await;
    let ticket = parse_ticket(&heya.cached(&expired).await);
    wait_outcome(db, ticket).await;
    db.sql(&format!(
        "UPDATE lookup_request SET finished_at=now()-interval '31 days' WHERE id='{ticket}'"
    ))
    .await;
    worker.stop().await;
    let worker = service.start("worker").await;
    eventually("expired lookup cleared", async || {
        (db.sql(&format!(
            "SELECT count(*) FROM lookup_request WHERE id='{ticket}'"
        ))
        .await
            == "0")
            .then_some(())
    })
    .await;
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE entity_id=$1::uuid")
        .bind(Uuid::parse_str(&expired).unwrap())
        .execute(&heya.pool)
        .await
        .unwrap();
    assert_eq!(
        heya.state(&expired, "failed").await["error_code"],
        "request_expired"
    );
    assert_eq!(heya.sync().await["submitted"], 0);
    assert_eq!(stub.count("/3/tv/7788"), 1);
    worker.stop().await;
}

async fn local_selection(metadata: &Metadata<'_>, a: &Installation, heya: &Backend<'_>) {
    for id in [991, 992] {
        metadata
            .stub
            .document(&format!("/3/tv/{id}"), json!({"id":id,"name":"Twin"}));
        a.api.discover(&a.token, "tv", &id.to_string()).await;
    }
    let local = heya.series("ambiguous", "Twin", None).await;
    heya.queue(&local, &json!({"kind":"tv","query":"Twin"}))
        .await;
    let review = heya.state(&local, "needs_selection").await;
    assert!(review["entity_id"].is_null());
    let receipt = format!("/v1/lookups/{}", text(&review["request_id"]));
    assert_eq!(a.get(&receipt, 404).await["code"], "not_found");
    let outcome = a.api.authenticated(&heya.token, &receipt, 200).await;
    let candidates = array(&outcome["candidates"]);
    assert_eq!(candidates.len(), 2);
    let choice = text(&candidates[0]["id"]);
    heya.cli(&["select", &local, choice]).await;
    let chosen = heya.state(&local, "ready").await;
    assert_eq!(chosen["entity_id"], choice);
    assert_eq!(chosen["snapshot"]["record"]["title"], "Twin");
}

async fn local_changes(
    metadata: &Metadata<'_>,
    a: &Installation,
    heya: &Backend<'_>,
    local: &[String],
    loser: &str,
) {
    let winner = a.api.discover(&a.token, "tv", "990").await;
    metadata
        .service
        .cli(&[
            "catalog",
            "correct",
            "merge",
            loser,
            "--target",
            &winner,
            "--actor",
            "fixture",
            "--reason",
            "confirmed",
        ])
        .await;
    for id in local {
        eventually("merged provider edition", async || {
            heya.sync().await;
            let row = heya.cached(id).await;
            (row["entity_id"] == winner).then_some(())
        })
        .await;
    }
    let latest = heya.cached(&local[0]).await;
    assert_eq!(latest["snapshot"]["record"]["title"], "Series");
    let edits = json!({"title":"Local title"});
    assert_eq!(latest["local_edits"], edits);
    heya.db
        .sql("UPDATE metadata_sync SET cursor=0 WHERE feed_key='catalog'")
        .await;
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
        .bind(Uuid::parse_str(&winner).unwrap())
        .execute(&heya.pool)
        .await
        .unwrap();
    assert_eq!(heya.sync().await["reads"], 3);
    assert_eq!(heya.cached(&local[0]).await, latest);
    assert_eq!(heya.sync().await["reads"], 0);
    let replacement = &local[2];
    sqlx::query(
        "UPDATE entities_details SET key='tmdb',value='997' WHERE entity_id=$1 AND key='tvmaze'",
    )
    .bind(Uuid::parse_str(replacement).unwrap())
    .execute(&heya.pool)
    .await
    .unwrap();
    heya.cli(&[
        "enqueue",
        replacement,
        r#"{"kind":"tv","ids":{"tmdb":"997"}}"#,
        "--retry",
    ])
    .await;
    let missed = heya.state(replacement, "no_match").await;
    assert_eq!(missed["snapshot"], latest["snapshot"]);
    metadata
        .service
        .cli(&[
            "catalog",
            "correct",
            "retire",
            &winner,
            "--actor",
            "fixture",
            "--reason",
            "withdrawn",
        ])
        .await;
    heya.state(&local[1], "deleted").await;
    let cached = heya.state(&local[0], "deleted").await;
    assert!(cached["snapshot"].is_null());
    assert_eq!(cached["local_edits"], edits);
    let evidence = json!({"kind":"tv","ids":{"tmdb":"990"}});
    assert_eq!(
        a.submit(&intent(evidence, &[]), 200).await.json()["state"],
        "no_match"
    );
}

fn parse_ticket(row: &Value) -> Uuid {
    Uuid::parse_str(text(&row["request_id"])).unwrap()
}

async fn wait_outcome(db: &Database<'_>, ticket: Uuid) {
    eventually("known lookup outcome", async || {
        (db.sql(&format!(
            "SELECT outcome IS NOT NULL FROM lookup_request WHERE id='{ticket}'"
        ))
        .await
            == "t")
            .then_some(())
    })
    .await;
}

async fn local_languages(metadata: &Metadata<'_>, a: &Installation, heya: &Backend<'_>) {
    let Metadata { service, db, stub } = metadata;
    stub.document("/3/tv/2100", json!({"id":2100,"name":"First"}));
    let mut evidence = json!({"kind":"tv","ids":{"tmdb":"2100"}});
    let english = heya
        .series("english", "First", Some(("tmdb", "2100")))
        .await;
    heya.queue(&english, &evidence).await;
    let bound = heya.state(&english, "ready").await;
    let id = Uuid::parse_str(text(&bound["entity_id"])).unwrap();
    let path = format!("/v1/catalog/{id}");
    stub.json_route("/3/tv/2100",|url| {
        let danish = url.query_pairs().any(|(key,value)|key=="language" && value=="da-DK");
        json!({"id":2100,"name":if danish {"Dansk"} else {"Updated"},"translations":{"translations":[
            {"iso_639_1":"ja","iso_3166_1":"JP","data":{"name":"作品"}}
        ]}})
    });
    db.sql("UPDATE source_record SET fresh_until=now() WHERE provider='tmdb' AND external='2100'")
        .await;
    a.ensure(&format!("{path}/ensure")).await;
    heya.sync().await;
    assert_eq!(heya.cached(&english).await["snapshot"]["revision"], 2);
    evidence["language"] = json!("da-DK");
    let danish = heya.series("danish", "First", Some(("tmdb", "2100"))).await;
    heya.queue(&danish, &evidence).await;
    assert_eq!(
        heya.state(&danish, "ready").await["snapshot"]["record"]["language"],
        "en-US"
    );
    a.ensure(&format!("{path}/ensure?language=da-DK")).await;
    heya.sync().await;
    assert_eq!(
        heya.cached(&danish).await["snapshot"]["record"]["title"],
        "Dansk"
    );
    assert_eq!(
        heya.cached(&english).await["snapshot"]["record"]["title"],
        "Updated"
    );
    heya.service
        .cli_result(
            &[
                "metadata",
                "enqueue",
                &danish,
                r#"{"kind":"person","ids":{"tmdb":"456"}}"#,
            ],
            false,
        )
        .await;
    assert_eq!(heya.cached(&danish).await["entity_id"], json!(id));
    evidence["language"] = json!("JA-jp");
    let japanese = heya
        .series("japanese", "First", Some(("tmdb", "2100")))
        .await;
    heya.queue(&japanese, &evidence).await;
    assert_eq!(
        heya.state(&japanese, "ready").await["snapshot"]["record"]["title"],
        "作品"
    );
    sqlx::query("UPDATE entity_metadata SET document_key=NULL WHERE entity_id=$1")
        .bind(Uuid::parse_str(&japanese).unwrap())
        .execute(&heya.pool)
        .await
        .unwrap();
    service.cli(&["catalog", "reset-stream"]).await;
    heya.sync().await;
    assert_eq!(
        heya.cached(&japanese).await["snapshot"]["revision"],
        a.get(&format!("{path}?language=ja-JP"), 200).await["revision"]
    );
}
