//! How a media server follows what it has already bound: the change feed, the
//! documents, and records that were merged or retired.

use reqwest::Method;
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Api, Postgres, Service, eventually};

async fn changes(api: &Api, token: &str, query: &str) -> Value {
    api.authenticated(token, &format!("/v1/changes{query}"), 200)
        .await
}

/// The document that now holds a record. A media server that already has the
/// record sends its ETag, and then gets the newest.
async fn document(api: &Api, token: &str, record: Value) -> Value {
    let page = api
        .post(token, "/v1/exchange", &json!({"records":[record]}), 200)
        .await;
    assert_eq!(page["records"][0]["status"], 200, "{page}");
    page["records"][0]["document"].clone()
}

fn address(document: &Value) -> String {
    format!(
        "/v1/documents/{}/{}/{}",
        document["language"].as_str().unwrap(),
        document["id"].as_str().unwrap(),
        document["version"].as_str().unwrap()
    )
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_item_keeps_its_answer_while_a_refresh_fails() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb".into()),
    ]);
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "reader"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    stub.reply(77, 200, json!({"title": "Kept title"}));
    let film = api.discover(&token, "movie", "77").await;
    eventually("every section of the film is answered", async || {
        (db.sql("SELECT count(*) FROM sources WHERE state IN ('waiting','running')")
            .await
            == "0")
            .then_some(())
    })
    .await;
    // One item with one source, which is due.
    db.sql(
        "DELETE FROM sources WHERE id<>(SELECT s.id FROM sources s JOIN terms t ON t.id=s.language_id
             WHERE s.provider='tmdb' AND s.section='movie' AND t.code='en-US')",
    )
    .await;
    assert_eq!(db.sql("SELECT count(*) FROM sources").await, "1");
    let old = document(&api, &token, json!({"id": film})).await;

    stub.reply(77, 503, json!({}));
    db.sql("UPDATE sources SET checked_at=now()-interval '31 days'")
        .await;
    service.cli(&["cron", "run", "refresh"]).await;
    let lookup = json!({"kind": "movie", "ids": {"tmdb": "77"}, "language": "en-US"});
    let mut seen = Vec::new();
    eventually("the refresh to give up", async || {
        let state = db.sql("SELECT state FROM sources").await;
        // Before, between and after the tries: the same document, and no wait.
        let now = document(&api, &token, json!({"id": film})).await;
        assert_eq!(now["version"], old["version"], "{state}");
        let found = api.post(&token, "/v1/discoveries", &lookup, 200).await;
        assert_eq!(found["state"], "resolved", "{state}");
        seen.push(state.clone());
        // Do not sit out the pauses between the tries.
        db.sql("UPDATE sources SET retry_at=now() WHERE state='waiting'")
            .await;
        db.sql("UPDATE providers SET next_start_at=now(),blocked_until=NULL WHERE provider='tmdb'")
            .await;
        (state == "failed").then_some(())
    })
    .await;
    assert!(seen.iter().any(|state| state != "failed"), "{seen:?}");
    assert_eq!(stub.calls(77, "en-US"), 4, "one answer and three tries");
    worker.stop().await;
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn changes_documents_merges_and_retirements() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "follower"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    stub.reply(
        77,
        200,
        json!({"title":"First title","translations":{"translations":[
            {"iso_639_1":"da","iso_3166_1":"DK","data":{"title":"Dansk titel"}}]}}),
    );
    let first = api.discover(&token, "movie", "77").await;
    let second = api.discover(&token, "movie", "78").await;
    let danish = api
        .authenticated(&token, &format!("/v1/catalog/{first}?language=da-DK"), 200)
        .await;
    assert_eq!(danish["record"]["title"], "Dansk titel", "{danish}");

    // The head shows the same, without what takes longer to read.
    let path = format!("/v1/catalog/{first}?language=da-DK&view=head");
    let top = api.authenticated(&token, &path, 200).await;
    assert_eq!(top["revision"], danish["revision"]);
    for key in ["id", "title", "overview", "date", "genres", "ratings"] {
        assert_eq!(top["record"][key], danish["record"][key], "{key}: {top}");
    }
    assert_eq!(top["record"]["counts"], json!({}), "{top}");
    let kinds: Vec<&Value> = top["record"]["artwork"]
        .as_array()
        .unwrap()
        .iter()
        .map(|picture| &picture["category"])
        .collect();
    let mut once = kinds.clone();
    once.dedup();
    assert_eq!(kinds, once, "{top}");
    api.authenticated(&token, &format!("/v1/catalog/{first}?view=other"), 400)
        .await;

    // Read the whole feed one event at a time, as after a long absence.
    let mut page = changes(&api, &token, "?limit=1").await;
    let stream = page["stream_id"].as_str().unwrap().to_owned();
    let mut named = Vec::new();
    loop {
        let events = page["changes"].as_array().unwrap();
        assert!(events.len() <= 1, "{page}");
        named.extend(events.iter().map(|e| e["entity_id"].clone()));
        if page["next"] == page["head"] {
            break;
        }
        let after = page["next"].as_i64().unwrap();
        page = changes(
            &api,
            &token,
            &format!("?stream_id={stream}&after={after}&limit=1"),
        )
        .await;
    }
    assert!(named.contains(&json!(first)) && named.contains(&json!(second)));
    let since = |head: &Value| format!("?stream_id={stream}&after={head}");
    let head = page["head"].clone();
    assert_eq!(
        changes(&api, &token, &since(&head)).await["changes"],
        json!([])
    );

    // A document never changes at its address. New content has a new one.
    let old = document(&api, &token, json!({"id":first})).await;
    let held = api.get(&address(&old), 200).await;
    assert!(held.text().contains("First title"));
    let etag = held.json()["items"][0]["etag"].clone();
    assert!(etag.is_string(), "{}", held.text());
    stub.reply(77, 200, json!({"title":"Second title"}));
    db.sql("UPDATE sources SET checked_at=now()-interval '31 days'")
        .await;
    let receipt = api
        .post(
            &token,
            &format!("/v1/catalog/{first}/ensure"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(&token, &receipt).await;
    let events = eventually("the change to be published", async || {
        let page = changes(&api, &token, &since(&head)).await;
        (!page["changes"].as_array().unwrap().is_empty()).then_some(page)
    })
    .await;
    assert_eq!(events["changes"][0]["entity_id"], json!(first), "{events}");
    let new = document(&api, &token, json!({"id":first,"etag":etag})).await;
    assert_ne!(new["version"], old["version"]);
    assert!(
        api.get(&address(&new), 200)
            .await
            .text()
            .contains("Second title")
    );
    // Whoever still reads the old address gets the old bytes or is sent on.
    let still = api.get(&address(&old), 200).await;
    assert!(
        still.body == held.body || still.url.path() == address(&new),
        "{}",
        still.text()
    );
    // The fixed address of the record leads to the current version.
    let fixed = address(&new);
    let fixed = fixed.rsplit_once('/').unwrap().0;
    assert_eq!(api.get(fixed, 200).await.url.path(), address(&new));

    // A merged record leads to the one that took it over.
    let head = events["head"].clone();
    service
        .cli(&["catalog", "correct", "merge", &second, "--target", &first])
        .await;
    let redirected = api
        .send(
            api.request(Method::GET, &format!("/v1/catalog/{second}"), Some(&token)),
            200,
        )
        .await;
    assert_eq!(redirected.json()["record"]["id"], json!(first));
    let events = changes(&api, &token, &since(&head)).await;
    let redirect = events["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity_id"] == json!(second))
        .unwrap_or_else(|| panic!("{events}"));
    assert_eq!(redirect["action"], "redirect");
    assert_eq!(redirect["target"], json!(first));

    service.cli(&["catalog", "correct", "retire", &first]).await;
    api.send(
        api.request(Method::GET, &format!("/v1/catalog/{first}"), Some(&token)),
        410,
    )
    .await;
    worker.stop().await;
    running.stop().await;
}

/// The trigger that the service gives every connection of its own.
const PENDING: &str = include_str!("../../src/pending_changes.sql");

/// Changes for these items, numbered by one commit after a short wait.
fn commit(items: &[&str]) -> String {
    let rows = items
        .iter()
        .map(|item| format!("INSERT INTO pending_change VALUES('{item}','changed',NULL);"))
        .collect::<String>();
    format!("BEGIN; {rows} SELECT pg_sleep(0.3); COMMIT;")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_item_has_one_row_and_a_reader_misses_nothing() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "reader"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let [a, b, c] = [
        "00000000-0000-4000-8000-00000000000a",
        "00000000-0000-4000-8000-00000000000b",
        "00000000-0000-4000-8000-00000000000c",
    ];
    for item in [a, b, c] {
        db.sql(&format!("{PENDING} {}", commit(&[item]))).await;
    }
    let first = changes(&api, &token, "?limit=1").await;
    assert_eq!(first["changes"][0]["entity_id"], a, "{first}");
    let stream = first["stream_id"].as_str().unwrap();
    // The row that the reader would read next goes further on.
    db.sql(&format!("{PENDING} {}", commit(&[b]))).await;
    let mut after = first["next"].as_i64().unwrap();
    let mut seen = Vec::new();
    loop {
        let query = format!("?stream_id={stream}&after={after}&limit=1");
        let page = changes(&api, &token, &query).await;
        seen.extend(page["changes"].as_array().unwrap().iter().cloned());
        after = page["next"].as_i64().unwrap();
        if page["next"] == page["head"] {
            break;
        }
    }
    let named: Vec<_> = seen.iter().map(|e| e["entity_id"].clone()).collect();
    assert_eq!(named, [c, b], "{seen:?}");
    assert_eq!(db.sql("SELECT count(*) FROM changes").await, "3");

    // Two commits with the same items in the other order both go through.
    for _ in 0..5 {
        let one = format!("{PENDING} {}", commit(&[a, b]));
        let other = format!("{PENDING} {}", commit(&[b, a]));
        tokio::join!(db.sql(&one), db.sql(&other));
    }
    assert_eq!(db.sql("SELECT count(*) FROM changes").await, "3");

    // A merge stays when the item that was merged away is named again.
    db.sql(&format!(
        "{PENDING} BEGIN; INSERT INTO pending_change VALUES('{c}','merged','{a}'); COMMIT; {}",
        commit(&[c])
    ))
    .await;
    assert_eq!(
        db.sql(&format!(
            "SELECT string_agg(action,',' ORDER BY id) FROM changes WHERE item_uuid='{c}'"
        ))
        .await,
        "merged,changed"
    );
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn pictures_carry_the_votes_of_the_kept_answer() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "voter"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    let picture = |path: &str, votes: u32| {
        json!({"file_path":path,"iso_639_1":"en","width":500,"height":750,
            "vote_count":votes,"vote_average":6.5})
    };
    stub.reply(
        77,
        200,
        json!({"title":"Voted","images":{"posters":[picture("/liked.jpg",12),picture("/other.jpg",0)]}}),
    );
    let film = api.discover(&token, "movie", "77").await;
    let votes =
        "SELECT string_agg(url||'='||coalesce(votes::text,'-'),',' ORDER BY url) FROM artwork
                 WHERE url IN ('/liked.jpg','/other.jpg')";
    eventually("the pictures are saved", async || {
        (db.sql(votes).await == "/liked.jpg=12,/other.jpg=-").then_some(())
    })
    .await;
    let before = document(&api, &token, json!({"id": film})).await;
    worker.stop().await;

    // As saved before votes were kept.
    db.sql("UPDATE artwork SET votes=NULL,score=NULL").await;
    let changes = "SELECT last_change FROM service";
    let at = db.sql(changes).await;
    service.cli(&["picture-votes"]).await;
    assert_eq!(db.sql(votes).await, "/liked.jpg=12,/other.jpg=-");
    assert_ne!(db.sql(changes).await, at, "the media server hears of it");
    // A second run finds nothing to do.
    let at = db.sql(changes).await;
    service.cli(&["picture-votes"]).await;
    assert_eq!(db.sql(changes).await, at);
    let after = document(&api, &token, json!({"id": film})).await;
    let pictures = api.authenticated(&token, &address(&after), 200).await;
    let text = pictures.to_string();
    assert!(
        text.contains("\"votes\":12") && text.contains("\"score\":6.5"),
        "{text}"
    );
    // The same votes came back, so it is the same document as before.
    assert_eq!(before["version"], after["version"]);

    // The order decides between pictures that are otherwise equal, so votes
    // never move one, also when the kept answer lists them another way.
    db.sql("UPDATE artwork SET votes=NULL,score=NULL,position=CASE url WHEN '/liked.jpg' THEN 9 ELSE 1 END")
        .await;
    service.cli(&["picture-votes"]).await;
    assert_eq!(db.sql(votes).await, "/liked.jpg=12,/other.jpg=-");
    let places = "SELECT string_agg(position::text,',' ORDER BY url) FROM artwork";
    assert_eq!(db.sql(places).await, "9,1");
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn each_anime_entry_keeps_its_poster() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "viewer"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    stub.reply(77, 200, json!({"title":"Two entries"}));
    running.api().discover(&token, "movie", "77").await;
    worker.stop().await;
    db.sql("INSERT INTO terms(family,code,name) VALUES ('language','en-US','English') ON CONFLICT DO NOTHING")
        .await;
    for (aid, anilist) in [(10, 100), (20, 200)] {
        let body = json!({"data":{"Media":{"id":anilist,"type":"ANIME","format":"TV",
            "title":{"english":format!("Entry {aid}")},
            "coverImage":{"extraLarge":format!("https://img.example/{anilist}.jpg")}}}});
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        std::io::Write::write_all(&mut gzip, body.to_string().as_bytes()).unwrap();
        let body = hex::encode(gzip.finish().unwrap());
        db.sql(&format!(
            "WITH source AS (
               INSERT INTO sources(item_id,language_id,provider,section,key,state)
               SELECT i.id,t.id,'anilist','anime','1/{aid}/{anilist}','ready'
               FROM items i JOIN terms t ON t.code='en-US' WHERE i.title='Two entries'
               RETURNING id)
             INSERT INTO answers(source_id,received_at,checksum,body)
             SELECT id,now(),sha256(''::bytea),'\\x{body}'::bytea FROM source RETURNING source_id"
        ))
        .await;
    }
    service.cli(&["reparse", "--provider", "anilist"]).await;
    assert_eq!(
        db.sql("SELECT string_agg(url,' ' ORDER BY url) FROM artwork WHERE type='entry_poster'")
            .await,
        "https://img.example/100.jpg https://img.example/200.jpg"
    );
    running.stop().await;
}
