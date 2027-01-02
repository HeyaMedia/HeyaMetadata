//! Workers that save answers about one item at the same time.
use std::time::Duration;

use axum::response::IntoResponse;
use serde_json::json;

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

const SONG: &str = "11111111-2222-4333-8444-000000000002";

async fn reaches(db: &Database<'_>, what: &str, sql: &str, wanted: &str) {
    eventually(what, async || {
        (db.sql(sql).await.trim() == wanted).then_some(())
    })
    .await;
}

/// The other worker is a session of the test: it has the song, as after saving
/// an answer about it, and then wants the song's row at LRCLIB.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_sources_of_a_song_settle_at_once_without_a_deadlock() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    fixture.request_route("/api/v2/search", |_, _| {
        axum::Json(
            json!([{"id":91,"artistName":"The Boats","trackName":"Harbor",
            "albumName":"Pier","duration":213,"instrumental":false,"hasPlainLyrics":true,
            "hasSyncedLyrics":true,"hasWordSync":false}]),
        )
        .into_response()
    });
    let mut service = Service::metadata(db.url());
    for (name, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "audiodb,lrclib".into()),
        ("HEYA_METADATA_ENABLED", "audiodb,lrclib".into()),
        ("HEYA_METADATA_AUDIODB_KEY", "made-up".into()),
    ] {
        service.settings.insert(name, value);
    }
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES('{SONG}','song','Harbor');
         INSERT INTO items(kind,title) VALUES('artist','The Boats');
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credits(id) VALUES(88);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
           SELECT 88,id,0,title FROM items WHERE kind='artist';
         INSERT INTO songs(item_id,artist_credit_id,length_ms)
           SELECT id,88,213000 FROM items WHERE kind='song';
         INSERT INTO musicbrainz_updates(sequence,snapshot) VALUES(1,true);
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;"
    ))
    .await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    let rules = "SELECT count(*) FROM source_rules WHERE provider IN ('lrclib','audiodb')";
    reaches(&db, "the sources are known", rules, "2").await;
    db.sql("UPDATE source_rules SET public=provider IN ('lrclib','audiodb')")
        .await;

    // A row that another worker is saving does not hold up the others.
    db.sql(&format!(
        "INSERT INTO sources(provider,section,key,state,lease_until)
         VALUES('audiodb','song','{SONG}','running',now()+interval '1 hour')"
    ))
    .await;
    let saving = format!(
        "BEGIN; SELECT 'first' FROM items WHERE uuid='{SONG}' FOR NO KEY UPDATE;
         UPDATE sources SET state='missing',checked_at=now(),lease_until=NULL
           WHERE provider='audiodb' AND key='{SONG}';
         DO $$ BEGIN
           -- Until the worker has the answer of LRCLIB and wants to save it.
           FOR n IN 1..400 LOOP
             EXIT WHEN EXISTS (SELECT FROM pg_stat_activity
               WHERE datname=current_database() AND wait_event_type='Lock');
             PERFORM pg_sleep(0.05); PERFORM pg_stat_clear_snapshot();
           END LOOP;
         END $$;
         SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
           AND wait_event_type='Lock';
         UPDATE sources SET retry_at=NULL WHERE provider='lrclib' AND key='{SONG}' RETURNING 'second';
         COMMIT;"
    );
    let api = server.api();
    let other = db.sql_within(&saving, Duration::from_secs(40));
    let open = async {
        let holds = "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
            AND state='active' AND query LIKE '%pg_sleep(0.05)%' AND query NOT LIKE '%holds%'";
        reaches(&db, "the other worker holds the song /*holds*/", holds, "1").await;
        api.get(&format!("/v1/catalog/{SONG}"), 200).await;
    };
    let (other, ()) = tokio::join!(other, open);
    assert!(
        other.contains("first") && other.contains("second"),
        "{other}"
    );
    assert!(
        other.lines().any(|l| l.trim() == "1"),
        "nobody waited: {other}"
    );
    let state = "SELECT state FROM sources WHERE provider='lrclib'";
    reaches(&db, "the answer of LRCLIB", state, "ready").await;
    assert!(!worker.log().contains("could not save"), "{}", worker.log());
    assert!(!worker.log().contains("deadlock"), "{}", worker.log());
    worker.stop().await;
    server.stop().await;
}

/// A list of related artists names one that is joined with its MusicBrainz
/// artist while the list is saved.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_answer_follows_an_artist_that_is_joined_while_it_is_saved() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    fixture.document(
        "/artist/900/related",
        json!({"data":[{"id":7,"name":"The Boats","type":"artist"}],"total":1}),
    );
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", "deezer".into());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(kind,title) VALUES('artist','Someone'),('artist','The Boats'),('artist','Boats');
         INSERT INTO artists(item_id) SELECT id FROM items;
         INSERT INTO external_ids(item_id,kind,provider,value)
           SELECT id,'artist','deezer',CASE title WHEN 'Someone' THEN '900' ELSE '7' END
           FROM items WHERE title<>'Boats';",
    )
    .await;
    let joining = "BEGIN;
         UPDATE external_ids SET item_id=(SELECT id FROM items WHERE title='Boats') WHERE value='7';
         DELETE FROM items WHERE title='The Boats';
         DO $$ BEGIN
           -- Until the worker has found the artist and waits to name it.
           FOR n IN 1..400 LOOP
             EXIT WHEN EXISTS (SELECT FROM pg_stat_activity
               WHERE datname=current_database() AND wait_event_type='Lock');
             PERFORM pg_sleep(0.05); PERFORM pg_stat_clear_snapshot();
           END LOOP;
         END $$;
         SELECT 'waiting '||count(*) FROM pg_stat_activity WHERE datname=current_database()
           AND wait_event_type='Lock';
         COMMIT;";
    let join = db.sql_within(joining, Duration::from_secs(40));
    let work = async {
        let holds = "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
            AND state='active' AND query LIKE '%pg_sleep(0.05)%' AND query NOT LIKE '%holds%'";
        reaches(&db, "the join is under way /*holds*/", holds, "1").await;
        db.sql(
            "INSERT INTO sources(item_id,provider,section,key,state,retry_at)
             SELECT id,'deezer','artist','900/related','waiting',now() FROM items WHERE title='Someone'",
        )
        .await;
        service.start("worker").await
    };
    let (join, worker) = tokio::join!(join, work);
    assert!(join.contains("waiting 1"), "nobody waited: {join}");
    let state = "SELECT state||' '||attempts FROM sources WHERE key='900/related'";
    reaches(&db, "the list of related artists", state, "ready 0").await;
    let named = "SELECT i.title FROM relations r JOIN items i ON i.id=r.other_id";
    assert_eq!(db.sql(named).await.trim(), "Boats");
    assert!(!worker.log().contains("could not save"), "{}", worker.log());
    worker.stop().await;
}
