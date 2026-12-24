use super::support::{Postgres, Service, eventually};

/// Every row that names either artist, in one text.
const EVERYTHING: &str = "SELECT string_agg(line, E'\n' ORDER BY line) FROM (
    SELECT 'item '||(to_jsonb(t)-'changed_at')::text AS line FROM heya.items t WHERE id IN (1,2)
    UNION ALL SELECT 'artist '||to_jsonb(t)::text FROM heya.artists t WHERE item_id IN (1,2)
    UNION ALL SELECT 'id '||to_jsonb(t)::text FROM heya.external_ids t WHERE item_id IN (1,2)
    UNION ALL SELECT 'title '||to_jsonb(t)::text FROM heya.titles t WHERE item_id IN (1,2)
    UNION ALL SELECT 'art '||to_jsonb(t)::text FROM heya.artwork t WHERE item_id IN (1,2)
    UNION ALL SELECT 'credit '||to_jsonb(t)::text FROM heya.artist_credit_names t WHERE artist_id IN (1,2)
    UNION ALL SELECT 'merge '||to_jsonb(t)::text FROM heya.item_merges t
) rows";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_joined_store_artist_can_be_put_back() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    let home = tempfile::tempdir().unwrap();
    service
        .settings
        .insert("HOME", home.path().to_str().unwrap().to_owned());
    service.cli(&["migrate"]).await;
    let store = "01a2a3ca-0000-7000-8000-000000000001";
    let artist = "11111111-1111-4111-8111-111111111111";
    db.sql(&format!(
        "INSERT INTO heya.items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES
             (1,'{store}','artist','Echo'),(2,'{artist}','artist','Echo');
         INSERT INTO heya.artists(item_id,latest_release) VALUES(1,'a store release'),(2,NULL);
         INSERT INTO heya.musicbrainz_records(item_id,sequence,checksum) VALUES(2,1,1);
         INSERT INTO heya.external_ids(item_id,kind,provider,value) VALUES
             (1,'artist','deezer','7'),(2,'artist','musicbrainz','{artist}');
         INSERT INTO heya.titles(item_id,title,provider,type) VALUES(1,'Echo','deezer','name'),(2,'Echo','musicbrainz','name');
         INSERT INTO heya.artwork(item_id,provider,type,url) VALUES
             (1,'deezer','poster','https://example.test/a'),(1,'wikidata','poster','https://example.test/b'),
             (2,'wikidata','poster','https://example.test/b');
         UPDATE heya.items SET image_id=(SELECT min(id) FROM heya.artwork) WHERE id=1;
         INSERT INTO heya.artist_credits(id) VALUES(5);
         INSERT INTO heya.artist_credit_names(artist_credit_id,artist_id,position,name) VALUES(5,1,0,'Echo')"
    ))
    .await;
    let before = db.sql(EVERYTHING).await;
    let directory = home.path().join(".cache/heya/import/artist-merge-before");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("pairs.tsv"), format!("{store}\t{artist}\n")).unwrap();

    let worker = service.start("worker").await;
    service.cli(&["cron", "run", "artist_join"]).await;
    eventually("the join", async || {
        (db.sql("SELECT count(*) FROM heya.items WHERE id=1").await == "0").then_some(())
    })
    .await;
    worker.stop().await;
    assert_eq!(
        db.sql("SELECT new_uuid::text FROM heya.item_merges").await,
        artist
    );

    let saved = std::fs::read_to_string(directory.join(format!("{store}.json"))).unwrap();
    let restore = std::fs::read_to_string(directory.join("restore.sql")).unwrap();
    db.sql(&format!(
        "SELECT set_config('heya.pair',$pair${saved}$pair$,false);\n{restore}"
    ))
    .await;
    assert_eq!(db.sql(EVERYTHING).await, before);
}
