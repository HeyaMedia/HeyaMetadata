//! The daily Wikipedia portion survives restarts and concurrent workers.
use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn wikipedia_backfill_queues_only_one_portion_of_new_biographies() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO providers(provider,interval_ms,slots) VALUES('wikipedia',1000,1)
         ON CONFLICT(provider) DO UPDATE SET paused=false,blocked_until=NULL;
         INSERT INTO source_rules(provider,public) VALUES('wikipedia',true)
         ON CONFLICT(provider) DO UPDATE SET public=true;
         INSERT INTO items(kind,title) SELECT 'artist','Ensemble '||n FROM generate_series(1,504) n;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT id,'artist','wikidata','Q'||id FROM items WHERE title<>'Ensemble 504';
         INSERT INTO descriptions(item_id,provider,type,text)
         SELECT id,'discogs','biography','An existing biography.' FROM items WHERE title='Ensemble 1';
         INSERT INTO sources(provider,section,key,state)
         SELECT 'wikipedia','artist',uuid::text,'missing' FROM items WHERE title='Ensemble 2';",
    )
    .await;
    let tick = include_str!("../../src/catalog/more/wikipedia_backfill.sql").replace("$1", "500");
    let count = "SELECT count(*) FROM sources WHERE provider='wikipedia' AND section='artist' AND state='waiting';";
    db.sql("UPDATE providers SET paused=true WHERE provider='wikipedia';")
        .await;
    db.sql(&tick).await;
    assert_eq!(db.sql(count).await.trim(), "0");
    db.sql("UPDATE providers SET paused=false WHERE provider='wikipedia';")
        .await;
    let _ = tokio::join!(db.sql(&tick), db.sql(&tick));
    assert_eq!(db.sql(count).await.trim(), "500");
    db.sql(&tick).await;
    assert_eq!(db.sql(count).await.trim(), "500");
    db.sql(
        "UPDATE sources SET checked_at=now()-interval '25 hours' WHERE section='artist_backfill';",
    )
    .await;
    db.sql(&tick).await;
    assert_eq!(db.sql(count).await.trim(), "501");
    assert_eq!(
        db.sql("SELECT count(*) FROM sources WHERE section='artist' AND state='missing';")
            .await
            .trim(),
        "1"
    );
}
