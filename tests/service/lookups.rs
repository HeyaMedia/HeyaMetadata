//! What a media server is told when it asks who something is. MusicBrainz is the
//! service's own copy, so its records are rows here.

use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Postgres, Service};

const ADA: &str = "00000000-0000-4000-8000-0000000000a1";
const FIRST_ALEX: &str = "00000000-0000-4000-8000-0000000000b1";
const SECOND_ALEX: &str = "00000000-0000-4000-8000-0000000000b2";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_lookup_finds_offers_or_misses() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "lookups"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title,disambiguation) VALUES
             ('{ADA}','artist','Ada',NULL),
             ('{FIRST_ALEX}','artist','Alex','singer'),
             ('{SECOND_ALEX}','artist','Alex','drummer');
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,'musicbrainz',uuid::text FROM items;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;"
    ))
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let ask = async |evidence: Value, choice: Option<&Value>| {
        let mut body = json!({"key": Uuid::new_v4(), "evidence": evidence});
        if let Some(choice) = choice {
            body["entity_id"] = choice.clone();
        }
        api.post(&token, "/v1/lookups", &body, 200).await
    };

    let known = ask(json!({"kind":"artist","ids":{"musicbrainz":ADA}}), None).await;
    assert_eq!(known["state"], "ready", "{known}");
    let record = api
        .authenticated(
            &token,
            &format!("/v1/catalog/{}", known["entity_id"].as_str().unwrap()),
            200,
        )
        .await;
    assert_eq!(record["record"]["title"], "Ada");

    let unknown = ask(
        json!({"kind":"artist","ids":{"musicbrainz":"00000000-0000-4000-8000-0000000000ff"}}),
        None,
    )
    .await;
    assert_eq!(unknown["state"], "no_match", "{unknown}");
    let nobody = ask(json!({"kind":"artist","query":"Nobody"}), None).await;
    assert_eq!(nobody["state"], "no_match", "{nobody}");

    // Two artists carry the name, so the server has to say which.
    let alex = json!({"kind":"artist","query":"Alex"});
    let offered = ask(alex, None).await;
    assert_eq!(offered["state"], "needs_selection", "{offered}");
    let candidates = offered["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "{offered}");
    assert!(offered["entity_id"].is_null(), "{offered}");
    let chosen = ask(
        json!({"kind":"artist","language":"en-US"}),
        Some(&candidates[1]["id"]),
    )
    .await;
    assert_eq!(chosen["state"], "ready", "{chosen}");
    assert_eq!(chosen["entity_id"], candidates[1]["id"]);
    running.stop().await;
}
