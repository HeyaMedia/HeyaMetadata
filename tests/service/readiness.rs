use reqwest::{StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service, eventually};

struct Check<'a> {
    service: &'a Service,
    api: Api,
    token: String,
    fixture: &'a Movies,
    db: &'a Database<'a>,
}

impl Check<'_> {
    async fn get(&self, path: &str, code: u16) -> Value {
        self.api.authenticated(&self.token, path, code).await
    }

    async fn post(&self, path: &str, code: u16) -> Value {
        self.api.post(&self.token, path, &json!({}), code).await
    }

    async fn lookup(&self, evidence: Value, code: u16) -> Value {
        self.api
            .post(
                &self.token,
                "/v1/lookups",
                &json!({"key":Uuid::new_v4(),"evidence":evidence,"sections":[]}),
                code,
            )
            .await
    }

    async fn wait(&self, route: &str, receipt: &Value, state: &str) -> Value {
        let path = format!("/v1/{route}/{}", receipt["request_id"].as_str().unwrap());
        eventually(&format!("{route} state {state}"), async || {
            let row = self.get(&path, 200).await;
            match row["state"].as_str().unwrap() {
                "pending" | "queued" | "running" => None,
                status => {
                    assert_eq!(status, state, "{row}");
                    Some(row)
                }
            }
        })
        .await
    }

    async fn ensure(&self, path: &str, state: &str) -> Value {
        let receipt = self.post(path, 202).await;
        assert_eq!(receipt["state"], "pending");
        self.wait("requests", &receipt, state).await
    }

    async fn fetch(&self, kind: &str, scheme: &str, id: &str) -> String {
        self.api.discover_by(&self.token, kind, scheme, id).await
    }
}

fn mbid(n: u128) -> Uuid {
    Uuid::from_u128(0x00000000_0000_4000_8000_000000000000 + n)
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn provider_readiness_and_retention() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "readiness"]).await;
    let server = service.start("serve").await;
    let check = Check {
        service: &service,
        api: server.api(),
        token,
        fixture: &fixture,
        db: &db,
    };
    quota(&check).await;
    music(&check).await;
    anime(&check).await;
    retention(&check).await;
    server.stop().await;
}

async fn quota(check: &Check<'_>) {
    let Check {
        service,
        fixture,
        db,
        ..
    } = check;
    service.cli(&["budget", "omdb", "1"]).await;
    db.sql("UPDATE providers SET interval_ms=5 WHERE provider IN ('omdb','tmdb','musicbrainz','lastfm','deezer','anidb')").await;
    let worker = service.start("worker").await;
    let mut paths = Vec::new();
    for id in [801, 802, 803] {
        fixture.reply(
            id,
            200,
            json!({"title":format!("Movie {id}"),"imdb_id":format!("tt{id:07}")}),
        );
        let uid = check.fetch("movie", "tmdb", &id.to_string()).await;
        paths.push(format!("/v1/catalog/{uid}/ensure?section=ratings"));
    }
    worker.stop().await;
    fixture.json_route("/omdb", |url| {
        let id = url.query_pairs().find(|(name, _)| name == "i").unwrap().1;
        json!({"Response":"True","imdbID":id,"Type":"movie","Ratings":[{"Source":"Internet Movie Database","Value":"8/10"}]})
    });
    // A queued request reserves the last credit before a worker starts.
    let ticket = check.post(&paths[0], 202).await;
    assert_eq!(check.post(&paths[1], 503).await["code"], "provider_paused");
    assert_eq!(fixture.count("/omdb"), 0);
    // An operator may lower the budget after admission. Both workers must
    // still enforce the new limit at the moment of the upstream call.
    service.cli(&["budget", "omdb", "2"]).await;
    let tickets = [ticket, check.post(&paths[1], 202).await];
    service.cli(&["budget", "omdb", "1"]).await;
    let first = service.start("worker").await;
    let second = service.start("worker").await;
    eventually("both OMDb requests finish", async || {
        (db.sql("SELECT count(*) FROM source_record WHERE provider='omdb' AND state IN ('ready','failed')").await == "2").then_some(())
    }).await;
    let mut states = Vec::new();
    for ticket in &tickets {
        states.push(
            check
                .get(
                    &format!("/v1/requests/{}", ticket["request_id"].as_str().unwrap()),
                    200,
                )
                .await,
        );
    }
    let loser = states
        .iter()
        .position(|row| row["state"] == "failed")
        .unwrap();
    assert_eq!(states[loser]["error_code"], "quota_exhausted");
    assert_eq!(states[loser]["attempts"], 0);
    assert_eq!(states[1 - loser]["state"], "ready");
    assert_eq!(fixture.count("/omdb"), 1);
    first.stop().await;
    second.stop().await;
    let worker = service.start("worker").await;
    let stats = check.get("/stats", 200).await;
    let omdb = stats["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "omdb")
        .unwrap();
    assert_eq!(omdb["quota_remaining"], 0);
    assert_eq!(omdb["quota_used"], 1);
    assert!(omdb["next_credit_seconds"].as_u64().unwrap() > 86_000);
    assert_eq!(
        check.post(&paths[1 - loser], 200).await["state"],
        "resolved"
    );
    assert_eq!(check.post(&paths[2], 503).await["code"], "provider_paused");
    assert_eq!(fixture.count("/omdb"), 1);
    db.sql("UPDATE provider_charge SET bucket=now()-interval '25 hours' WHERE provider='omdb'")
        .await;
    check.ensure(&paths[loser], "ready").await;
    assert_eq!(fixture.count("/omdb"), 2);
    service.cli(&["budget", "lastfm", "1"]).await;
    db.sql("INSERT INTO provider_charge(provider,bucket) VALUES ('lastfm',date_trunc('month',now(),'UTC'))").await;
    let remaining = "SELECT remaining FROM provider_usage WHERE provider='lastfm'";
    assert_eq!(db.sql(remaining).await, "0");
    db.sql("UPDATE provider_charge SET bucket=bucket-interval '1 month' WHERE provider='lastfm'")
        .await;
    assert_eq!(db.sql(remaining).await, "1");
    worker.stop().await;
}

fn release_group(n: usize) -> Value {
    json!({"id":mbid(10_000+n as u128),"title":format!("Album {n}"),"primary-type":"Album","artist-credit":[{"artist":{"id":mbid(41),"name":"Anchor"}}]})
}

fn browse(url: &reqwest::Url, total: usize) -> Value {
    let query = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(query["artist"], mbid(41).to_string());
    assert_eq!(query["inc"], "artist-credits");
    assert_eq!(query["limit"], "100");
    let start = query["offset"].parse::<usize>().unwrap();
    json!({"release-group-count":total,"release-group-offset":start,"release-groups":(start..total.min(start+100)).map(release_group).collect::<Vec<_>>()})
}

async fn music(check: &Check<'_>) {
    let Check {
        service,
        fixture,
        db,
        ..
    } = check;
    let artist = mbid(41);
    fixture.document("/artist/808", json!({"id":808,"name":"Anchor"}));
    fixture.document(&format!("/ws/2/artist/{artist}"), json!({"id":artist,"name":"Anchor","relations":[{"url":{"resource":"https://www.deezer.com/artist/808"}},{"url":{"resource":"https://www.discogs.com/artist/808"}}],"release-groups":[release_group(0)]}));
    fixture.json_route("/ws/2/release-group", |url| browse(url, 116));
    let worker = service.start("worker").await;
    let uid = check.fetch("artist", "deezer", "808").await;
    let multi = check
        .lookup(
            json!({"kind":"artist","ids":{"deezer":"808","musicbrainz":artist}}),
            202,
        )
        .await;
    assert_eq!(
        check.wait("lookups", &multi, "ready").await["entity_id"],
        uid
    );
    let path = format!("/v1/catalog/{uid}");
    let ensure = format!("{path}/ensure?section=release_groups");
    assert_eq!(
        check.get(&path, 200).await["record"]["counts"]["release_group"],
        1
    );
    check.post(&format!("{ensure}:100"), 400).await;
    check.ensure(&ensure, "ready").await;
    let record = check.get(&path, 200).await["record"].take();
    assert_eq!(record["counts"]["release_group"], 100);
    assert_eq!(record["metrics"]["musicbrainz.release_groups.total"], 116);
    check.ensure(&format!("{ensure}:100"), "ready").await;
    let latest = check.get(&path, 200).await;
    assert_eq!(latest["record"]["counts"]["release_group"], 116);
    assert_eq!(latest["record"]["title"], "Anchor");
    assert_eq!(
        latest["record"]["metrics"]["musicbrainz.release_groups.through"],
        116
    );
    assert_eq!(check.post(&ensure, 200).await["state"], "resolved");
    check.post(&format!("{ensure}:200"), 400).await;
    assert_eq!(fixture.count("/ws/2/release-group"), 2);

    // Refreshing page one discards the old end cursor, but retains verified links.
    fixture.json_route("/ws/2/release-group", |url| browse(url, 117));
    db.sql("UPDATE source_record SET fresh_until=now() WHERE external LIKE '%/release-groups/%'")
        .await;
    check.ensure(&ensure, "ready").await;
    let revised = check.get(&path, 200).await["record"].take();
    assert_eq!(revised["metrics"]["musicbrainz.release_groups.total"], 117);
    assert_eq!(
        revised["metrics"]["musicbrainz.release_groups.through"],
        100
    );
    assert_eq!(revised["counts"]["release_group"], 116);
    check.ensure(&format!("{ensure}:100"), "ready").await;
    let latest = check.get(&path, 200).await;
    assert_eq!(
        latest["record"]["metrics"]["musicbrainz.release_groups.through"],
        117
    );
    assert_eq!(latest["record"]["counts"]["release_group"], 117);
    db.sql(
        "UPDATE source_record SET fresh_until=now() WHERE external LIKE '%/release-groups/0100'",
    )
    .await;
    fixture.json_route("/ws/2/release-group", |url| {
        let mut page = browse(url, 116);
        page["release-groups"][0]["artist-credit"][0]["artist"] =
            json!({"id":mbid(99),"name":"Anchor"});
        page
    });
    assert_eq!(
        check.ensure(&format!("{ensure}:100"), "failed").await["error_code"],
        "invalid_response"
    );
    assert_eq!(check.get(&path, 200).await, latest);
    assert!(
        !fixture
            .paths()
            .keys()
            .any(|key| key.starts_with("/ws/2/release/"))
    );
    throttling(check, &path, &latest, worker).await;
}

async fn throttling(
    check: &Check<'_>,
    path: &str,
    latest: &Value,
    worker: super::support::RunningService,
) {
    let Check {
        service,
        fixture,
        db,
        ..
    } = check;
    fixture.document("/2.0/", json!({"error":29,"message":"too many requests"}));
    let last = check
        .post(&format!("{path}/ensure?section=lastfm"), 202)
        .await;
    eventually("Last.fm applied backoff", async || {
        (db.sql("SELECT next_start_at>now()+interval '250 seconds' FROM providers WHERE provider='lastfm'").await == "t").then_some(())
    }).await;
    assert_eq!(fixture.count("/2.0/"), 1);
    db.sql("UPDATE source_record SET deadline=now()-interval '1 second' WHERE provider='lastfm' AND state='queued'").await;
    assert_eq!(&check.get(path, 200).await, latest);
    let mut headers = header::HeaderMap::new();
    headers.insert("x-discogs-ratelimit-remaining", "0".parse().unwrap());
    headers.insert(header::RETRY_AFTER, "96".parse().unwrap());
    fixture.route(
        "/artists/808",
        StatusCode::OK,
        json!({"id":808,"name":"Anchor"}),
        headers,
    );
    check
        .ensure(&format!("{path}/ensure?section=discogs"), "ready")
        .await;
    assert_eq!(db.sql("SELECT next_start_at>now()+interval '85 seconds' FROM providers WHERE provider='discogs'").await, "t");
    let mut headers = header::HeaderMap::new();
    headers.insert(header::RETRY_AFTER, "100000".parse().unwrap());
    fixture.route(
        &format!("/ws/2/artist/{}", mbid(81)),
        StatusCode::SERVICE_UNAVAILABLE,
        json!({}),
        headers,
    );
    let ticket = check
        .lookup(json!({"kind":"artist","ids":{"musicbrainz":mbid(81)}}), 202)
        .await;
    assert_eq!(
        check.wait("lookups", &ticket, "failed").await["error_code"],
        "rate_limited"
    );
    assert_eq!(db.sql("SELECT next_start_at>now()+interval '99000 seconds' FROM providers WHERE provider='musicbrainz'").await, "t");
    check
        .lookup(json!({"kind":"artist","ids":{"musicbrainz":mbid(82)}}), 503)
        .await;
    assert_eq!(fixture.count(&format!("/ws/2/artist/{}", mbid(82))), 0);
    worker.stop().await;
    let worker = service.start("worker").await;
    check.wait("requests", &last, "failed").await;
    assert_eq!(fixture.count("/2.0/"), 1);
    worker.stop().await;
}

async fn anime(check: &Check<'_>) {
    let Check {
        service,
        fixture,
        db,
        ..
    } = check;
    let worker = service.start("worker").await;
    fixture.document(
        "/3/tv/1200",
        serde_json::from_str(include_str!("../fixtures/series-1200.synthetic.json")).unwrap(),
    );
    let uid = check.fetch("anime", "tmdb", "1200").await;
    let cours = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cours.json");
    service
        .cli(&["catalog", "import", &uid, "anime_lists", cours])
        .await;
    let path = format!("/v1/catalog/{uid}");
    let saved = check.get(&path, 200).await;
    fixture.image(
        "/httpapi",
        b"<?xml version=\"1.0\"?><error code=\"330\">Anime not found</error>".to_vec(),
        std::time::Duration::ZERO,
    );
    check
        .ensure(&format!("{path}/ensure?section=anidb:16000"), "missing")
        .await;
    assert_eq!(
        db.sql("SELECT blocked_until IS NULL FROM providers WHERE provider='anidb'")
            .await,
        "t"
    );
    fixture.image(
        "/httpapi",
        b"<error code=\"500\">banned</error>".to_vec(),
        std::time::Duration::ZERO,
    );
    let failure = check
        .ensure(&format!("{path}/ensure?section=anidb:16001"), "failed")
        .await;
    assert_eq!(failure["error_code"], "anidb_banned");
    assert_eq!(failure["attempts"], 1);
    assert_eq!(
        db.sql(
            "SELECT next_start_at>now()+interval '55 minutes' FROM providers WHERE provider='anidb'"
        )
        .await,
        "t"
    );
    assert_eq!(check.get(&path, 200).await, saved);
    assert_eq!(fixture.count("/httpapi"), 2);
    worker.stop().await;
}

async fn retention(check: &Check<'_>) {
    let Check {
        service,
        fixture,
        db,
        ..
    } = check;
    let worker = service.start("worker").await;
    fixture.document("/3/search/person", json!({"results":[]}));
    let ticket = check
        .lookup(
            json!({"kind":"person","ids":{},"query":"Ephemeral","upstream":true}),
            202,
        )
        .await;
    let result = check.wait("lookups", &ticket, "no_match").await;
    worker.stop().await;
    let head = check.get("/v1/changes", 200).await;
    let count = db.sql("SELECT count(*) FROM projection").await;
    db.sql(
        "UPDATE catalog_change SET published_at=now()-interval '91 days' WHERE seq<=2;
        UPDATE source_record SET deadline=now()-interval '32 days' WHERE kind='search_person';
        UPDATE receipt SET created_at=now()-interval '32 days';
        UPDATE lookup_request SET finished_at=now()-interval '32 days' WHERE kind='person'",
    )
    .await;
    let worker = service.start("worker").await;
    for (query, expected) in [
        ("SELECT floor FROM stream", "2"),
        ("SELECT count(*) FROM receipt", "0"),
    ] {
        eventually(query, async || {
            (db.sql(query).await == expected).then_some(())
        })
        .await;
    }
    assert_eq!(
        db.sql("SELECT count(*) FROM source_record WHERE kind='search_person'")
            .await,
        "0"
    );
    assert_eq!(db.sql("SELECT count(*) FROM projection").await, count);
    let reset = format!(
        "/v1/changes?stream_id={}&after=1",
        head["stream_id"].as_str().unwrap()
    );
    assert_eq!(check.get(&reset, 409).await["code"], "reset_cursor");
    let page = check.get("/v1/changes", 200).await;
    assert_eq!(page["changes"][0]["seq"], 3);
    assert_eq!(page["head"], head["head"]);
    check
        .get(
            &format!("/v1/lookups/{}", result["request_id"].as_str().unwrap()),
            404,
        )
        .await;
    db.sql("UPDATE catalog_change SET published_at=now()-interval '92 days'")
        .await;
    worker.stop().await;
    let worker = service.start("worker").await;
    eventually("retention reaches stream head", async || {
        (db.sql("SELECT head=floor FROM stream").await == "t").then_some(())
    })
    .await;
    let page = check.get("/v1/changes", 200).await;
    assert!(page["changes"].as_array().unwrap().is_empty());
    assert_eq!(page["next"], page["head"]);
    assert_eq!(page["head"], head["head"]);
    worker.stop().await;
}
