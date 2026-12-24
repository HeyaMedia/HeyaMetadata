//! The store fallback through real workers. Provider replies are recorded shapes.
use axum::{Json, http::StatusCode, response::IntoResponse};
use reqwest::{Method, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service, eventually};

const KNOWN: &str = "00000000-0000-4000-8000-000000000071";

fn param(uri: &axum::http::Uri, name: &str) -> String {
    reqwest::Url::parse(&format!("http://fixture{uri}"))
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

fn track(id: u64, title: &str, seconds: u64, isrc: &str) -> Value {
    json!({"id":id,"readable":true,"title":title,"title_short":title,"title_version":"",
        "isrc":isrc,"duration":seconds,"type":"track",
        "artist":{"id":900,"name":"Store Artist","type":"artist"},
        "album":{"id":901,"title":"Store Release","type":"album"}})
}

fn apple(id: u64, title: &str) -> Value {
    json!({"wrapperType":"track","kind":"song","trackId":id,"trackName":title,
        "artistId":902,"artistName":"Store Artist","collectionId":903,
        "collectionName":"Store Release","trackTimeMillis":200_400,
        "releaseDate":"2024-03-01T12:00:00Z"})
}

fn known() -> Value {
    json!({"id":KNOWN,"title":"Beta","length":200_000,
        "artist-credit":[{"name":"Store Artist",
            "artist":{"id":"00000000-0000-4000-8000-000000000072","name":"Store Artist"}}]})
}

fn mbid(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02}")
}

fn recording(n: u8, title: &str, artist: &str) -> Value {
    json!({"id":mbid(n),"title":title,"length":200_000,
        "artist-credit":[{"name":artist,"artist":{"id":mbid(99),"name":artist}}]})
}

fn fixtures(stub: &Movies) {
    stub.request_route("/ws/2/recording", |parts, _| {
        let query = param(&parts.uri, "query");
        if query.contains("epsilon") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let by =
            |title: &str| query == format!("recording:\"{title}\" AND artist:\"store artist\"");
        let found = if query == "isrc:XXAAA2400002" {
            vec![known()]
        } else if by(r"why\? \(not\)\!") {
            vec![
                recording(81, "Why? (Not)!", "Store Artist"),
                recording(82, "Something Else", "Store Artist"),
            ]
        } else if by("omicron") {
            vec![
                recording(83, "Omicron", "Store Artist"),
                recording(84, "Omicron", "Store Artist"),
                recording(85, "Omicron", "Somebody"),
            ]
        } else if by(r"lambda \(remix\)") {
            vec![recording(86, "Lambda", "Store Artist")]
        } else if by("sigma") || query == "sigma" {
            vec![
                recording(87, "Sigma Nights", "Somebody"),
                recording(88, "Six Sigma", "Another"),
            ]
        } else {
            Vec::new()
        };
        Json(json!({"count":found.len(),"recordings":found})).into_response()
    });
    stub.document(&format!("/ws/2/recording/{KNOWN}"), known());
    stub.document(
        &format!("/ws/2/recording/{}", mbid(81)),
        recording(81, "Why? (Not)!", "Store Artist"),
    );
    stub.document(
        &format!("/ws/2/recording/{}", mbid(89)),
        recording(89, "Waited", "Store Artist"),
    );
    stub.request_route("/search/track", |parts, _| {
        assert_eq!(parts.headers["user-agent"], "MetadataClient/1.0");
        let query = param(&parts.uri, "q");
        let rows = if query.contains("\"alpha\"") {
            vec![track(1, "Alpha", 201, "XXAAA2400001")]
        } else if query.contains("\"beta\"") {
            vec![track(2, "Beta", 200, "XXAAA2400002")]
        } else if query.contains("\"gamma\"") {
            // Too long to agree, so Apple is asked.
            vec![track(3, "Gamma", 260, "XXAAA2400003")]
        } else if query.contains("\"zeta\"") {
            vec![
                track(6, "Zeta", 198, "XXAAA2400006"),
                track(7, "Zeta", 202, "XXAAA2400007"),
            ]
        } else if query.contains("\"theta\"") {
            vec![track(8, "Theta", 200, "")]
        } else {
            Vec::new()
        };
        Json(json!({"total":rows.len(),"data":rows})).into_response()
    });
    stub.request_route("/search", |parts, _| {
        assert_eq!(parts.headers["user-agent"], "MetadataClient/1.0");
        let rows = if param(&parts.uri, "term").ends_with(" gamma") {
            vec![apple(4, "Gamma")]
        } else {
            Vec::new()
        };
        Json(json!({"resultCount":rows.len(),"results":rows})).into_response()
    });
    for (id, title, isrc) in [
        (1, "Alpha", "XXAAA2400001"),
        (6, "Zeta", "XXAAA2400006"),
        (8, "Theta", ""),
        (9, "Omega", ""),
    ] {
        stub.document(&format!("/track/{id}"), track(id, title, 201, isrc));
    }
    stub.json_route(
        "/lookup",
        |_| json!({"resultCount":1,"results":[apple(4, "Gamma")]}),
    );
}

fn evidence(title: &str) -> Value {
    json!({"kind":"recording","query":title,"upstream":true,
        "hints":{"artist":"Store Artist","duration_ms":200_000}})
}

struct Check<'a> {
    api: Api,
    token: String,
    stub: &'a Movies,
    db: &'a Database<'a>,
}

impl Check<'_> {
    async fn send(&self, path: &str, body: &Value) -> Value {
        let response = self
            .api
            .request(Method::POST, path, Some(&self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
    }

    async fn settle(&self, body: &Value) -> Value {
        let first = self.send("/v1/lookups", body).await;
        let path = format!("/v1/lookups/{}", first["request_id"].as_str().unwrap());
        eventually("lookup outcome", async || {
            let row = self.api.authenticated(&self.token, &path, 200).await;
            (row["state"] != "pending").then_some(row)
        })
        .await
    }

    async fn lookup(&self, title: &str, state: &str) -> Value {
        let body = json!({"key":Uuid::new_v4(),"evidence":evidence(title),"sections":[]});
        let row = self.settle(&body).await;
        assert_eq!(row["state"], state, "{title}: {row}");
        row
    }

    async fn ids(&self, outcome: &Value) -> Value {
        let path = format!("/v1/catalog/{}", outcome["entity_id"].as_str().unwrap());
        self.api.authenticated(&self.token, &path, 200).await["record"]["ids"].take()
    }

    fn calls(&self) -> [usize; 3] {
        ["/ws/2/recording", "/search/track", "/search"].map(|path| self.stub.count(path))
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn store_search_follows_only_an_empty_musicbrainz_answer() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    fixtures(&stub);
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", "deezer,apple".into());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    // The first run has Deezer text search turned off.
    service
        .settings
        .insert("HEYA_METADATA_DEEZER_SEARCH", "false".into());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "test"]).await;
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    eventually("enabled stores", async || {
        let enabled = db
            .sql("SELECT count(*) FROM providers WHERE blocked_until IS DISTINCT FROM 'infinity' AND provider IN ('deezer','apple')")
            .await;
        (enabled == "2").then_some(())
    })
    .await;
    let check = Check {
        api: server.api(),
        token: token.clone(),
        stub: &stub,
        db: &db,
    };
    let found = check.lookup("Gamma", "ready").await;
    assert_eq!(check.ids(&found).await, json!({"apple":"4"}));
    assert_eq!(check.calls(), [1, 0, 1]);
    // Lookups by Deezer ID do not depend on the setting.
    let by_id = json!({"key":Uuid::new_v4(),"evidence":{"kind":"recording",
        "ids":{"deezer":"9"},"upstream":true},"sections":[]});
    let found = check.settle(&by_id).await;
    assert_eq!(check.ids(&found).await, json!({"deezer":"9"}));
    worker.stop().await;
    server.stop().await;

    // Without the setting, Deezer is searched before Apple.
    service.settings.remove("HEYA_METADATA_DEEZER_SEARCH");
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let check = Check {
        api: server.api(),
        token,
        stub: &stub,
        db: &db,
    };

    // Store only. MusicBrainz is asked by title, then by the store's code.
    let found = check.lookup("Alpha", "ready").await;
    assert_eq!(check.ids(&found).await, json!({"deezer":"1"}));
    assert_eq!(check.calls(), [3, 1, 1]);

    // The store's code leads back to MusicBrainz.
    let found = check.lookup("Beta", "ready").await;
    assert_eq!(check.ids(&found).await["musicbrainz"], KNOWN);
    assert_eq!(check.stub.count("/track/2"), 0);

    // A miss stays for 30 days at MusicBrainz and both stores.
    check.lookup("Delta", "no_match").await;
    let before = check.calls();
    check.lookup("Delta", "no_match").await;
    assert_eq!(check.calls(), before);
    let kept = db
        .sql("SELECT count(*) FROM source_record WHERE kind='search_recording' AND external LIKE '%delta%' AND fresh_until>now()+interval '29 days'")
        .await;
    assert_eq!(kept, "3");

    // MusicBrainz binds the one agreeing recording of a quoted search.
    let before = check.calls();
    let found = check.lookup("Why? (Not)!", "ready").await;
    assert_eq!(check.ids(&found).await["musicbrainz"], mbid(81));
    assert_eq!(check.calls(), [before[0] + 1, before[1], before[2]]);

    // Only agreeing recordings are offered.
    let choices = check.lookup("Omicron", "needs_selection").await;
    let mut offered: Vec<_> = choices["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["musicbrainz"].as_str().unwrap().to_owned())
        .collect();
    offered.sort();
    assert_eq!(offered, [mbid(83), mbid(84)]);

    // A remix does not bind to the original, and unrelated songs are no match.
    for title in ["Lambda (Remix)", "Sigma"] {
        let before = check.calls();
        let missed = check.lookup(title, "no_match").await;
        assert!(
            missed["candidates"].as_array().is_none_or(Vec::is_empty),
            "{missed}"
        );
        assert_eq!(check.calls(), before.map(|n| n + 1));
    }

    // A person searching without a duration still sees every result.
    let mut browse = evidence("Sigma");
    browse["hints"] = json!({"artist":"Store Artist"});
    let row = check
        .settle(&json!({"key":Uuid::new_v4(),"evidence":browse,"sections":[]}))
        .await;
    assert_eq!(row["state"], "needs_selection", "{row}");
    assert_eq!(row["candidates"].as_array().unwrap().len(), 2);

    // A text search waits behind a later lookup by ID at MusicBrainz.
    db.sql("UPDATE providers SET next_start_at=now()+interval '4 seconds',interval_ms=4000 WHERE provider='musicbrainz'")
        .await;
    let before = check.calls();
    let text = json!({"key":Uuid::new_v4(),"evidence":evidence("Upsilon"),"sections":[]});
    check.send("/v1/lookups", &text).await;
    let by_id = json!({"key":Uuid::new_v4(),"evidence":{"kind":"recording",
        "ids":{"musicbrainz":mbid(89)},"upstream":true},"sections":[]});
    check.settle(&by_id).await;
    assert_eq!(check.calls(), before);
    let row = check.settle(&text).await;
    assert_eq!(row["state"], "no_match", "{row}");
    db.sql("UPDATE providers SET interval_ms=10 WHERE provider='musicbrainz'")
        .await;

    // A failed MusicBrainz search is not a miss.
    let before = check.calls();
    check.lookup("Epsilon", "failed").await;
    assert_eq!(check.calls(), [before[0] + 1, before[1], before[2]]);

    // Two songs stay candidates. Selecting one uses its store identity.
    let choices = check.lookup("Zeta", "needs_selection").await;
    let candidates = choices["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in candidates {
        assert_eq!(candidate["store"]["provider"], "deezer");
        assert!(candidate.get("musicbrainz").is_none());
    }
    let chosen = candidates.iter().find(|c| c["store"]["id"] == "6").unwrap();
    let found = check
        .settle(
            &json!({"key":Uuid::new_v4(),"evidence":{"kind":"recording"},
            "candidate":chosen["candidate"],"sections":[]}),
        )
        .await;
    assert_eq!(check.ids(&found).await, json!({"deezer":"6"}));

    // Immediate discovery walks the same steps as the caller polls.
    let body = evidence("Theta");
    let found = eventually("immediate store discovery", async || {
        let row = check.send("/v1/discoveries", &body).await;
        (row["state"] != "pending").then_some(row)
    })
    .await;
    assert_eq!(found["state"], "resolved", "{found}");
    assert_eq!(check.ids(&found).await, json!({"deezer":"8"}));

    // A paused store is not a miss, and Apple does not stand in for it.
    check
        .db
        .sql("UPDATE providers SET paused=true WHERE provider='deezer'")
        .await;
    let before = check.calls();
    let failed = check.lookup("Kappa", "failed").await;
    assert_eq!(failed["error_code"], "service_unavailable");
    assert_eq!(check.calls(), [before[0] + 1, before[1], before[2]]);
    let paused = check
        .api
        .post(&check.token, "/v1/discoveries", &evidence("Kappa"), 503)
        .await;
    assert_eq!(paused["code"], "provider_paused");
    assert_eq!(check.stub.count("/search"), before[2]);
    worker.stop().await;
    server.stop().await;
}
