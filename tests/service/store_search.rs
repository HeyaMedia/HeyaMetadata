//! A song that our MusicBrainz copy does not know is looked for in the stores.
//! An answer counts only when artist and length agree.

use axum::{Json, response::IntoResponse};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

const KNOWN: &str = "00000000-0000-4000-8000-000000000071";
const ARTIST: &str = "00000000-0000-4000-8000-000000000072";

fn param(uri: &axum::http::Uri, name: &str) -> String {
    reqwest::Url::parse(&format!("http://fixture{uri}"))
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

fn track(id: u64, title: &str, artist: &str, seconds: u64) -> Value {
    json!({"id":id,"readable":true,"title":title,"title_short":title,"title_version":"",
        "isrc":format!("XXAAA240000{id}"),"duration":seconds,"type":"track",
        "artist":{"id":900,"name":artist,"type":"artist"},
        "album":{"id":901,"title":"Store Release","type":"album"}})
}

fn apple(id: u64, title: &str) -> Value {
    json!({"wrapperType":"track","kind":"song","trackId":id,"trackName":title,
        "artistId":902,"artistName":"Store Artist","collectionId":903,
        "collectionName":"Store Release","trackTimeMillis":200_400,
        "releaseDate":"2024-03-01T12:00:00Z"})
}

fn stores(stub: &Movies) {
    stub.request_route("/search/track", |parts, _| {
        let query = param(&parts.uri, "q");
        let rows = if query.ends_with(" alpha") {
            vec![track(1, "Alpha", "Store Artist", 201)]
        } else if query.ends_with(" gamma") {
            // A minute too long.
            vec![track(3, "Gamma", "Store Artist", 260)]
        } else if query.ends_with(" delta") {
            vec![track(5, "Delta", "Somebody Else", 200)]
        } else {
            Vec::new()
        };
        Json(json!({"total":rows.len(),"data":rows})).into_response()
    });
    stub.request_route("/search", |parts, _| {
        let rows = if param(&parts.uri, "term").ends_with(" gamma") {
            vec![apple(4, "Gamma")]
        } else {
            Vec::new()
        };
        Json(json!({"resultCount":rows.len(),"results":rows})).into_response()
    });
    stub.document("/track/1", track(1, "Alpha", "Store Artist", 201));
    stub.json_route(
        "/lookup",
        |_| json!({"resultCount":1,"results":[apple(4, "Gamma")]}),
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_stores_answer_what_musicbrainz_does_not_know() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    stores(&stub);
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "scanner"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('{ARTIST}','artist','Store Artist'), ('{KNOWN}','song','Beta');
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,'musicbrainz',uuid::text FROM items;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credits(id) VALUES (1000000);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT 1000000,id,0,title FROM items WHERE kind='artist';
         INSERT INTO songs(item_id,artist_credit_id,length_ms)
             SELECT id,1000000,200000 FROM items WHERE kind='song';"
    ))
    .await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    let lookup = async |title: &str| {
        let body = json!({"key":Uuid::new_v4(),"sections":[],"evidence":{
            "kind":"recording","query":title,
            "hints":{"artist":"Store Artist","duration_ms":200_000}}});
        let first = api
            .send(
                api.request(reqwest::Method::POST, "/v1/lookups", Some(&token))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.to_string()),
                if title == "Beta" { 200 } else { 202 },
            )
            .await
            .json();
        if first["state"] != "pending" {
            return first;
        }
        let path = format!("/v1/lookups/{}", first["request_id"].as_str().unwrap());
        eventually("the stores to answer", async || {
            let row = api.authenticated(&token, &path, 200).await;
            (row["state"] != "pending").then_some(row)
        })
        .await
    };
    let ids = async |outcome: &Value| {
        assert_eq!(outcome["state"], "ready", "{outcome}");
        let id = outcome["entity_id"].as_str().unwrap();
        let path = format!("/v1/catalog/{id}");
        api.authenticated(&token, &path, 200).await["record"]["ids"].take()
    };
    let asked = || ["/search/track", "/search"].map(|path| stub.count(path));

    // Our own copy knows it, so no store is asked.
    assert_eq!(ids(&lookup("Beta").await).await["musicbrainz"], KNOWN);
    assert_eq!(asked(), [0, 0]);

    assert_eq!(ids(&lookup("Alpha").await).await["deezer"], "1");
    assert_eq!(asked(), [1, 0]);

    // Deezer's song is too long to be this one, so Apple is asked.
    assert_eq!(ids(&lookup("Gamma").await).await["apple"], "4");
    assert_eq!(asked(), [2, 1]);

    // Another artist's song of the same name is not an answer.
    let other = lookup("Delta").await;
    assert_eq!(other["state"], "no_match", "{other}");
    worker.stop().await;
    running.stop().await;
}
