//! A fingerprint lives only in its job. A lost job must not stop it for good.

use serde_json::json;
use uuid::Uuid;

use super::support::{Database, Postgres, Service, eventually};

async fn jobs(db: &Database<'_>) -> String {
    db.sql("SELECT count(*) FROM river_job WHERE kind='fingerprint'")
        .await
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_lost_fingerprint_job_is_queued_again_or_given_up() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "fingerprints"]).await;
    let server = service.start("serve").await;
    let api = server.api();
    let ask = async || {
        let body = json!({
            "key": Uuid::new_v4(),
            "input": {"duration": 200, "fingerprint": "AQADtMmybfGO8NCN"},
        });
        api.post(&token, "/v1/lookups/fingerprint", &body, 202)
            .await
    };

    ask().await;
    assert_eq!(jobs(&db).await, "1");
    // A second caller of the same audio joins the job that is there.
    ask().await;
    assert_eq!(jobs(&db).await, "1");

    db.sql("DELETE FROM river_job WHERE kind='fingerprint'")
        .await;
    ask().await;
    assert_eq!(jobs(&db).await, "1", "no job for a caller who joins");

    // Without anybody asking, the sweep of a worker gives the source up.
    db.sql("DELETE FROM river_job WHERE kind='fingerprint'")
        .await;
    let worker = service.start("worker").await;
    eventually("the lookups to end", async || {
        (db.sql(
            "SELECT string_agg(DISTINCT s.state||' '||s.error||' '||l.state,',')
             FROM sources s JOIN lookup_sections w ON w.source_id=s.id
             JOIN lookups l ON l.id=w.lookup_id WHERE s.provider='acoustid'",
        )
        .await
            == "failed expired failed")
            .then_some(())
    })
    .await;
    worker.stop().await;
    server.stop().await;
}
