//! The daily Wikipedia portion survives restarts and concurrent workers, and
//! each step reads the same few rows however many artists there are.
use super::support::{Database, Postgres, Service};

/// One step with these limits: queued in a day, looked at in a day and in a step.
fn step(queued: u32, looked: u32, page: u32) -> String {
    include_str!("../../src/catalog/more/wikipedia_backfill.sql")
        .replace("$1", &queued.to_string())
        .replace("$2", &looked.to_string())
        .replace("$3", &page.to_string())
}

const WAITING: &str = "SELECT count(*) FROM sources WHERE provider='wikipedia' AND section='artist'
    AND state='waiting'";

/// Artists with a Wikidata ID, and all that lets the source be asked.
async fn artists(db: &Database<'_>, count: u32) {
    db.sql(&format!(
        "INSERT INTO providers(provider,interval_ms,slots) VALUES('wikipedia',1000,1)
         ON CONFLICT(provider) DO UPDATE SET paused=false,blocked_until=NULL;
         INSERT INTO source_rules(provider,public) VALUES('wikipedia',true)
         ON CONFLICT(provider) DO UPDATE SET public=true;
         INSERT INTO source_backfills(provider) VALUES('wikipedia');
         INSERT INTO items(kind,title) SELECT 'artist','Ensemble '||n FROM generate_series(1,{count}) n;
         INSERT INTO artists(item_id) SELECT id FROM items;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT id,'artist','wikidata','Q'||id FROM items WHERE id%2=0;
         INSERT INTO websites(item_id,provider,type,url)
         SELECT id,'musicbrainz','wikidata','https://www.wikidata.org/wiki/Q'||id FROM items WHERE id%2=1;"
    ))
    .await;
}

async fn number(db: &Database<'_>, sql: &str) -> i64 {
    db.sql(sql).await.trim().parse().unwrap()
}

/// Steps until the day has nothing more to do. Gives how many there were.
async fn day(db: &Database<'_>, step: &str) -> usize {
    for n in 0..100 {
        if db.sql(step).await.trim().is_empty() {
            return n;
        }
    }
    panic!("the day does not end");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn wikipedia_backfill_queues_one_portion_a_day_and_goes_round() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    artists(&db, 504).await;
    db.sql(
        "DELETE FROM external_ids WHERE item_id=(SELECT id FROM items WHERE title='Ensemble 504');
         DELETE FROM websites WHERE item_id=(SELECT id FROM items WHERE title='Ensemble 504');
         INSERT INTO descriptions(item_id,provider,type,text)
         SELECT id,'discogs','biography','An existing biography.' FROM items WHERE title='Ensemble 1';
         INSERT INTO sources(provider,section,key,state)
         SELECT 'wikipedia','artist',uuid::text,'missing' FROM items WHERE title='Ensemble 2';",
    )
    .await;
    let tick = step(500, 50_000, 100);
    db.sql("UPDATE providers SET paused=true WHERE provider='wikipedia'")
        .await;
    assert_eq!(day(&db, &tick).await, 0);
    assert_eq!(number(&db, WAITING).await, 0);
    db.sql("UPDATE providers SET paused=false WHERE provider='wikipedia'")
        .await;
    // Two workers at once: one of them leaves the step to the other.
    let _ = tokio::join!(day(&db, &tick), day(&db, &tick));
    day(&db, &tick).await;
    assert_eq!(number(&db, WAITING).await, 500);
    assert_eq!(day(&db, &tick).await, 0, "the day has its portion");
    let next = "UPDATE source_backfills SET began_at=now()-interval '25 hours'";
    db.sql(next).await;
    day(&db, &tick).await;
    assert_eq!(number(&db, WAITING).await, 501);
    assert_eq!(
        number(&db, "SELECT after_item FROM source_backfills").await,
        0
    );
    assert_eq!(day(&db, &tick).await, 0, "all were seen today");
    // One that comes later is found on the next round.
    db.sql(
        "INSERT INTO external_ids(item_id,kind,provider,value)
         SELECT id,'artist','wikidata','Q504' FROM items WHERE title='Ensemble 504'",
    )
    .await;
    db.sql(next).await;
    day(&db, &tick).await;
    assert_eq!(number(&db, WAITING).await, 502);
    let missing = "SELECT count(*) FROM sources WHERE section='artist' AND state='missing'";
    assert_eq!(number(&db, missing).await, 1);
    // A day looks at so many, also when none of them is new.
    db.sql(next).await;
    assert_eq!(day(&db, &step(500, 200, 100)).await, 2);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_step_reads_as_much_of_a_large_table_as_of_a_small_one() {
    let pg = Postgres::start().await;
    let (small, large) = (pg.database("small").await, pg.database("large").await);
    let read = async |db: &Database<'_>, count: u32| {
        artists(db, count).await;
        db.sql("VACUUM ANALYZE").await;
        let plan = db
            .sql(&format!(
                "EXPLAIN (ANALYZE,BUFFERS,COSTS off,TIMING off) {}",
                step(500, 50_000, 100)
            ))
            .await;
        for table in ["websites", "external_ids", "items", "artists"] {
            assert!(!plan.contains(&format!("Seq Scan on {table}")), "{plan}");
        }
        // The first line with buffers is that of the whole statement.
        let line = plan.lines().find(|l| l.contains("Buffers: shared hit="));
        let hit = line.unwrap().split("hit=").nth(1).unwrap();
        let hit: i64 = hit.split(' ').next().unwrap().parse().unwrap();
        hit
    };
    let (few, many) = tokio::join!(read(&small, 3_000), read(&large, 60_000));
    assert!(many < few * 2, "{few} pages, then {many}");
}
