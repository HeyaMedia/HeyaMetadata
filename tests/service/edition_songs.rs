//! A release group that a lookup offers says how many songs its editions have.

use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Postgres, Service};

/// Release groups `Sky` (official and other editions), `Tape` (no official
/// edition) and `Lost` (no edition), offered by one lookup. A disc of no known
/// length is stored as 0 songs.
const RECORDS: &str = "
SET search_path=heya,public;
INSERT INTO terms(family,code,name) VALUES
    ('release status','test-official','Official'), ('release status','test-other','Bootleg');
INSERT INTO items(uuid,kind,title)
    SELECT format('00000000-0000-4000-8000-%s', lpad(n::text,12,'0'))::uuid,
           (CASE WHEN n<10 THEN 'album' ELSE 'release' END)::item_kind, title
    FROM (VALUES (1,'Sky'),(2,'Tape'),(3,'Lost'),(11,'a'),(12,'b'),(13,'c'),(14,'d'),(21,'e')) x(n,title);
INSERT INTO albums(item_id) SELECT id FROM items WHERE kind='album';
INSERT INTO releases(item_id,album_id,status_id)
    SELECT r.id, g.id, t.id
    FROM (VALUES ('a','Sky','test-official'),('b','Sky','test-official'),('c','Sky','test-other'),
                 ('d','Sky','test-official'),('e','Tape','test-other')) x(release,album,status)
    JOIN items r ON r.title=x.release JOIN items g ON g.title=x.album
    JOIN terms t ON t.code=x.status;
INSERT INTO discs(release_id,position,track_count)
    SELECT i.id, x.position, x.songs
    FROM (VALUES ('a',1,6),('a',2,6),('b',1,14),('c',1,30),('d',1,3),('d',2,0),('e',1,9))
        x(release,position,songs)
    JOIN items i ON i.title=x.release;
";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn offered_release_groups_count_the_songs_of_their_editions() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "editions"]).await;
    db.sql(RECORDS).await;
    let lookup = Uuid::new_v4();
    db.sql(&format!(
        "SET search_path=heya,public;
         INSERT INTO lookups(id,client_id,kind,checksum,state,finished_at)
             SELECT '{lookup}',id,'album','\\x00','needs_selection',now() FROM clients;
         INSERT INTO lookup_candidates(lookup_id,position,item_id)
             SELECT '{lookup}',row_number() OVER (ORDER BY uuid)-1,id FROM items WHERE kind='album';"
    ))
    .await;
    let running = service.start("serve").await;
    let answer = running
        .api()
        .authenticated(&token, &format!("/v1/lookups/{lookup}"), 200)
        .await;
    let songs: Vec<(&str, &Value, &Value)> = answer["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["title"].as_str().unwrap(),
                &hit["songs_min"],
                &hit["songs_max"],
            )
        })
        .collect();
    assert_eq!(
        songs,
        [
            ("Sky", &json!(12), &json!(14)),
            ("Tape", &json!(9), &json!(9)),
            ("Lost", &Value::Null, &Value::Null),
        ],
        "{answer}"
    );
    running.stop().await;
}
