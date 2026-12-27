//! A Deezer number or an ISRC from the files leads to a song whose artist the
//! files name differently. Title and length must still agree.

use axum::{Json, response::IntoResponse};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

const ARTIST: &str = "00000000-0000-4000-8000-000000000081";
const OTHER: &str = "00000000-0000-4000-8000-000000000082";
const BETA: &str = "00000000-0000-4000-8000-000000000083";
const TWIN: &str = "00000000-0000-4000-8000-000000000084";
const TWIN_BY_OTHER: &str = "00000000-0000-4000-8000-000000000085";

fn track(id: u64, title: &str, isrc: &str) -> Value {
    json!({"id":id,"readable":true,"title":title,"title_short":title,"title_version":"",
        "isrc":isrc,"duration":200,"type":"track",
        "artist":{"id":900,"name":"Store Artist","type":"artist"},
        "album":{"id":901,"title":"Store Release","type":"album"}})
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn numbers_from_the_files_lead_to_a_song() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    for path in ["/search/track", "/search"] {
        stub.request_route(path, |_, _| {
            Json(json!({"total":0,"data":[],"resultCount":0,"results":[]})).into_response()
        });
    }
    stub.document("/track/1", track(1, "Alpha", "XXAAA2400001"));
    stub.document("/track/2", track(2, "Beta", "XXAAA2400002"));
    stub.document(
        "/track/isrc:XXAAA2400003",
        track(3, "Gamma", "XXAAA2400003"),
    );
    stub.document("/track/3", track(3, "Gamma", "XXAAA2400003"));
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "scanner"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('{ARTIST}','artist','Store Artist'), ('{OTHER}','artist','Somebody Else'),
             ('{BETA}','song','Beta'), ('{TWIN}','song','Delta'), ('{TWIN_BY_OTHER}','song','Delta');
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,'musicbrainz',uuid::text FROM items;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credits(id) VALUES (1000000),(1000001),(1000002);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT CASE uuid WHEN '{ARTIST}' THEN 1000000 ELSE 1000001 END,id,0,title
             FROM items WHERE kind='artist';
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT 1000002,id,0,'ストア' FROM items WHERE uuid='{ARTIST}';
         INSERT INTO songs(item_id,artist_credit_id,length_ms,isrcs)
             SELECT id,CASE uuid WHEN '{TWIN_BY_OTHER}' THEN 1000001 ELSE 1000000 END,200000,
                 ARRAY[CASE title WHEN 'Beta' THEN 'XXAAA2400002' ELSE 'XXAAA2400004' END]
             FROM items WHERE kind='song';"
    ))
    .await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    // An artist has the names in another script that releases use.
    let ask = json!({"ids": [ARTIST]});
    let names = api.post(&token, "/v1/catalog/names", &ask, 200).await;
    assert_eq!(
        names[0]["names"],
        json!([{"name": "ストア", "source": "release"}]),
        "{names}"
    );
    let lookup = async |title: &str, seconds: i64, numbers: Value| {
        let mut hints = json!({"artist":"Various Artists","duration_ms":seconds * 1000});
        for (key, value) in numbers.as_object().unwrap() {
            hints[key] = value.clone();
        }
        let evidence = json!({"kind":"recording","query":title,"hints":hints});
        let key = Uuid::new_v4();
        eventually("an answer", async || {
            let body = json!({"key":key,"sections":[],"evidence":evidence}).to_string();
            let request = api
                .request(reqwest::Method::POST, "/v1/lookups", Some(&token))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
            let answer = request.send().await.unwrap().text().await.unwrap();
            let row: Value = serde_json::from_str(&answer).unwrap();
            (row["state"] != "pending").then_some(row)
        })
        .await
    };
    let ids = async |outcome: Value| {
        assert_eq!(outcome["state"], "ready", "{outcome}");
        let path = format!("/v1/catalog/{}", outcome["entity_id"].as_str().unwrap());
        api.authenticated(&token, &path, 200).await["record"]["ids"].take()
    };
    let number = |id: u64| json!({"clue":{"deezer":id}});
    let code = |code: &str| json!({"isrc":code});

    // Without a number, the artist decides.
    let plain = lookup("Alpha", 200, json!({})).await;
    assert_eq!(plain["state"], "no_match", "{plain}");
    assert_eq!(
        ids(lookup("Alpha", 200, number(1)).await).await["deezer"],
        "1"
    );
    // The number's own code finds the MusicBrainz recording.
    let beta = ids(lookup("Beta", 200, number(2)).await).await;
    assert_eq!(beta["musicbrainz"], BETA);
    let beta = ids(lookup("Beta", 200, code("XXAAA2400002")).await).await;
    assert_eq!(beta["musicbrainz"], BETA);
    // MusicBrainz does not know the code, the store does.
    let gamma = ids(lookup("Gamma", 201, code("XXAAA2400003")).await).await;
    assert_eq!(gamma["deezer"], "3");

    // Two recordings with one code: a person decides.
    let twins = lookup("Delta", 200, code("XXAAA2400004")).await;
    assert_eq!(twins["state"], "needs_selection", "{twins}");
    assert_eq!(twins["candidates"].as_array().unwrap().len(), 2, "{twins}");

    // Another song, version or length is refused.
    for (title, seconds, numbers) in [
        ("Omega", 200, number(1)),
        ("Alpha (Live)", 200, number(1)),
        ("Alpha (Sped Up)", 200, number(1)),
        ("Alpha", 206, number(1)),
        ("Gamma", 206, code("XXAAA2400003")),
        ("Omega", 200, code("XXAAA2400002")),
    ] {
        let refused = lookup(title, seconds, numbers).await;
        assert_eq!(refused["state"], "no_match", "{title}: {refused}");
    }
    // The files name two different recordings.
    let both = json!({"clue":{"deezer":1},"isrc":"XXAAA2400009"});
    let refused = lookup("Alpha", 200, both).await;
    assert_eq!(refused["state"], "no_match", "{refused}");
    worker.stop().await;
    running.stop().await;
}
