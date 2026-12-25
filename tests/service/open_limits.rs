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
    let pg = Postgres::start("256m").await;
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
    let token = service.cli(&["client", "add", "media server"]).await;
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

    // A media server with a token is not one of the strangers, a made-up
    // token is.
    let with = async |token: &str| {
        api.request(Method::GET, &unmade(), Some(token))
            .header("x-forwarded-for", "203.0.113.7")
            .send()
            .await
            .unwrap()
    };
    let own = with(token.trim()).await;
    assert_eq!(own.status(), 404);
    assert_eq!(own.headers()[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(with("heya_made_up").await.status(), 429);
    // A private answer to a token is stored nowhere either.
    let private = api
        .request(Method::GET, "/v1/limits", Some(token.trim()))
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
