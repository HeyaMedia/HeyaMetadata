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
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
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

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_credit_names_a_musicbrainz_artist_by_its_mbid() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "links"]).await;
    let release = "00000000-0000-4000-8000-0000000000c1";
    db.sql(&format!(
        "INSERT INTO artist_credits(id) VALUES (1000000);
         INSERT INTO items(uuid,kind,title) VALUES
             ('{release}','release','Album'),
             ('{ADA}','artist','Ada'),
             ('00000000-0000-7000-8000-0000000000d1','artist','Shop Only');
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE title<>'Shop Only';
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         -- As most MusicBrainz artists, with shop IDs and no row for its own.
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,p.name,p.value FROM items,
                 (VALUES ('apple','1'),('deezer','2')) p(name,value) WHERE title='Ada';
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,'deezer','3' FROM items WHERE title='Shop Only';
         INSERT INTO releases(item_id,artist_credit_id)
             SELECT id,1000000 FROM items WHERE title='Album';
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT 1000000,id,CASE title WHEN 'Ada' THEN 0 ELSE 1 END,title
             FROM items WHERE kind='artist';"
    ))
    .await;
    let running = service.start("serve").await;
    let page = running
        .api()
        .authenticated(
            &token,
            &format!("/v1/catalog/{release}/links?relation=artist_credit"),
            200,
        )
        .await;
    let named: Vec<(&str, &str)> = page["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|link| {
            (
                link["target"]["scheme"].as_str().unwrap(),
                link["target"]["value"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(named, [("musicbrainz", ADA), ("deezer", "3")], "{page}");
    assert_eq!(page["links"][0]["external_ids"]["apple"], "1", "{page}");
    assert_eq!(
        page["links"][0]["external_ids"]["musicbrainz"], ADA,
        "{page}"
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_shared_credit_says_which_artist_of_a_name_is_the_guest() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "guests"]).await;
    // Ada sang with the first Alex. The second one only shares an unused credit
    // with her, and one that a shop made.
    db.sql(&format!(
        "INSERT INTO artist_credits(id) VALUES (1000000),(1000001),(1000002);
         INSERT INTO items(uuid,kind,title) VALUES
             ('{ADA}','artist','Ada'),('{FIRST_ALEX}','artist','Alex'),
             ('{SECOND_ALEX}','artist','Alex'),
             ('00000000-0000-4000-8000-0000000000e1','song','Together'),
             ('00000000-0000-7000-8000-0000000000e2','song','From A Shop');
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE title<>'From A Shop';
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT c.credit,i.id,c.place,i.title FROM (VALUES
                 (1000000,'{ADA}'::uuid,0),(1000000,'{FIRST_ALEX}',1),
                 (1000001,'{ADA}',0),(1000001,'{SECOND_ALEX}',1),
                 (1000002,'{ADA}',0),(1000002,'{SECOND_ALEX}',1)) c(credit,artist,place)
             JOIN items i ON i.uuid=c.artist;
         INSERT INTO songs(item_id,artist_credit_id)
             SELECT id,CASE title WHEN 'Together' THEN 1000000 ELSE 1000002 END
             FROM items WHERE kind='song';"
    ))
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let ask = async |artist: &str, name: &str| {
        let path = format!("/v1/artists/{artist}/guests?name={name}");
        api.authenticated(&token, &path, 200).await["guests"].clone()
    };
    assert_eq!(ask(ADA, "alex").await, json!([FIRST_ALEX]));
    assert_eq!(
        ask(ADA, "Ada").await,
        json!([]),
        "nobody is their own guest"
    );
    assert_eq!(ask(ADA, "Nobody").await, json!([]));
    assert_eq!(ask(SECOND_ALEX, "Alex").await, json!([]));
    api.authenticated(
        &token,
        "/v1/artists/00000000-0000-4000-8000-0000000000ff/guests?name=Alex",
        404,
    )
    .await;
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn receipt_ids_are_enough_to_read_results() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let post = async |path: &str, body: Value, status: u16| {
        let response = api
            .request(reqwest::Method::POST, path, None)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        serde_json::from_slice::<Value>(&response.bytes().await.unwrap()).unwrap()
    };
    let ask = async || {
        post(
            "/v1/lookups",
            json!({
                "key":Uuid::new_v4(),"evidence":{"kind":"movie","ids":{"tmdb":"913771"}}
            }),
            202,
        )
        .await
    };
    let (a, b) = tokio::join!(ask(), ask());
    assert_eq!(a["request_id"], b["request_id"]);
    let id = a["request_id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(id.get_version_num(), 4);
    let answers = post("/v1/exchange", json!({"receipts":[id,Uuid::new_v4()]}), 200).await;
    assert_eq!(answers["receipts"][0]["result"]["state"], "pending");
    assert_eq!(answers["receipts"][1]["status"], 404);
    assert_eq!(db.sql("SELECT count(*) FROM clients").await.trim(), "0");
    assert_eq!(
        db.sql("SELECT count(*) FROM lookups WHERE client_id IS NULL")
            .await
            .trim(),
        "1"
    );
    db.sql("UPDATE lookups SET state='no_match',finished_at=now()")
        .await;
    assert_eq!(
        api.get(&format!("/v1/lookups/{id}"), 200).await.json()["state"],
        "no_match"
    );
}
