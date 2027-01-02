//! What a caller without a token may have the service make.

use reqwest::{Method, header};
use uuid::Uuid;

use super::support::{Postgres, Service};

const ADA: &str = "00000000-0000-4000-8000-0000000000a1";
const BEA: &str = "00000000-0000-4000-8000-0000000000a2";
/// New documents of one address in a minute, few enough to use up in one.
const MINUTE: usize = 40;

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_address_without_a_token_may_make_only_so_many_documents() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_STRANGER_DOCUMENTS", MINUTE.to_string());
    // The documents outlive a restart.
    let data = tempfile::tempdir().unwrap();
    let data = data.path().to_str().unwrap().to_owned();
    service.settings.insert("HEYA_DATA_DIR", data.clone());
    service.settings.insert("HEYA_METADATA_DATA_DIR", data);
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES ('{ADA}','artist','Ada'),('{BEA}','artist','Bea');
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;"
    ))
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    // A proxy says who asked, so these are not the operator's own requests.
    let ask = async |path: &str, address: &str| {
        api.request(Method::GET, path, None)
            .header("x-forwarded-for", address)
            .send()
            .await
            .unwrap()
    };

    let made = ask(&format!("/v1/documents/en/{ADA}"), "203.0.113.9").await;
    assert_eq!(made.status(), 200);
    let existing = made.url().path().to_owned();

    // The document above was one of this minute\'s, if from another address.
    // The service's own name of the language: another is turned away uncounted.
    let language = existing.split('/').nth(3).unwrap().to_owned();
    let unmade = || {
        format!(
            "/v1/documents/{language}/{}/{}",
            Uuid::new_v4(),
            "0".repeat(24)
        )
    };
    for _ in 0..MINUTE {
        assert_eq!(ask(&unmade(), "203.0.113.7").await.status(), 404);
    }
    let answer = ask(&unmade(), "203.0.113.7").await;
    assert_eq!(answer.status(), 429);
    assert_eq!(answer.headers()[header::RETRY_AFTER], "60");

    // What exists is never held back, and another address has its own count.
    assert_eq!(ask(&existing, "203.0.113.7").await.status(), 200);
    assert_eq!(ask(&unmade(), "203.0.113.8").await.status(), 404);
    // Only the last name is the proxy's own. The others do not buy a new count.
    let forged = ask(&unmade(), "198.51.100.1, 203.0.113.7").await;
    assert_eq!(forged.status(), 429);
    assert_eq!(forged.headers()[header::CACHE_CONTROL], "private, no-store");

    // A private answer is stored nowhere.
    let private = api
        .request(Method::GET, "/v1/limits", None)
        .send()
        .await
        .unwrap();
    assert_eq!(private.status(), 200);
    assert_eq!(
        private.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    running.stop().await;

    // A new process knows of no document. A small one has no file of what it
    // holds, so it is worked out again: that is no making while it is there.
    let running = service.start("serve").await;
    let api = running.api();
    let ask = async |path: &str, address: &str| {
        api.request(Method::GET, path, None)
            .header("x-forwarded-for", address)
            .send()
            .await
            .unwrap()
    };
    let (one, same, next) = ("2001:db8:1:2::1", "2001:db8:1:2:ffff::9", "2001:db8:1:3::1");
    for _ in 0..MINUTE {
        assert_eq!(ask(&unmade(), one).await.status(), 404);
    }
    // All of an IPv6 /64 share one count.
    assert_eq!(ask(&unmade(), same).await.status(), 429);
    assert_eq!(ask(&unmade(), next).await.status(), 404);
    let fixed = format!("/v1/documents/en/{ADA}");
    assert_eq!(ask(&fixed, same).await.status(), 200);
    // One that is not made is a making at its fixed address too.
    let fixed = format!("/v1/documents/en/{BEA}");
    assert_eq!(ask(&fixed, same).await.status(), 429);
    assert_eq!(ask(&fixed, next).await.status(), 200);
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn one_address_has_a_store_searched_only_so_often() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // One more album than an address may have searched in an hour.
    db.sql(
        "INSERT INTO items(uuid,kind,title) VALUES (gen_random_uuid(),'artist','Ada');
         INSERT INTO artists(item_id) SELECT id FROM items;
         INSERT INTO artist_credits(id) VALUES (1000000);
         INSERT INTO artist_credit_names(artist_credit_id,position,artist_id,name)
             SELECT 1000000,0,id,'Ada' FROM items;
         INSERT INTO items(uuid,kind,title)
             SELECT lpad(to_hex(n),32,'0')::uuid,'album','Island '||n FROM generate_series(1,5001) n;
         INSERT INTO albums(item_id,artist_credit_id) SELECT id,1000000 FROM items WHERE kind='album';",
    )
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let search = async |ids: Vec<Uuid>, address: &str| {
        let body = serde_json::json!({ "store_searches": ids });
        let request = api
            .request(Method::POST, "/v1/exchange", None)
            .header("x-forwarded-for", address)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        let answer = api.send(request, 200).await.json();
        let states = answer["store_searches"].as_array().unwrap().iter();
        states
            .map(|s| s["state"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for from in (1..=5_000_u128).step_by(50) {
        let states = search(
            (from..from + 50).map(Uuid::from_u128).collect(),
            "203.0.113.7",
        )
        .await;
        assert!(states.iter().all(|state| state == "pending"), "{from}");
    }
    let (first, last) = (Uuid::from_u128(1), Uuid::from_u128(5_001));
    // What is asked already costs nothing more.
    let states = search(vec![first, last], "203.0.113.7").await;
    assert_eq!(states, ["pending", "unavailable"]);
    assert_eq!(search(vec![last], "203.0.113.8").await, ["pending"]);
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn only_provider_lookups_spend_the_catalog_allowance() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = super::fixtures::Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES ('{ADA}','artist','Ada');
         INSERT INTO items(uuid,kind,title)
             SELECT lpad(to_hex(n),32,'0')::uuid,'movie','Island '||n FROM generate_series(1,13) n;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,'tmdb',id::text FROM items WHERE kind='movie';"
    ))
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let local = format!("/v1/catalog/{ADA}");
    api.get(&local, 200).await;
    for n in 1..=12 {
        api.get(&format!("/v1/catalog/{}", Uuid::from_u128(n)), 202)
            .await;
    }
    api.get(&local, 200).await;
    let last = Uuid::from_u128(13);
    let limited = api.get(&format!("/v1/catalog/{last}"), 429).await;
    assert_eq!(limited.headers[header::RETRY_AFTER], "60");
    assert_eq!(limited.json()["code"], "too_many_requests");
    let body = serde_json::json!({"records":[{"id":last},{"id":ADA},{"id":Uuid::new_v4()}]});
    let batch = api
        .send(
            api.request(Method::POST, "/v1/exchange", None)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            200,
        )
        .await;
    assert_eq!(batch.headers[header::RETRY_AFTER], "60");
    let answers = &batch.json()["records"];
    assert_eq!(answers[0]["status"], 429);
    assert_eq!(answers[0]["code"], "too_many_requests");
    assert_eq!(answers[1]["status"], 413); // Read this one directly.
    assert_eq!(answers[2]["status"], 404);
    running.stop().await;
}
