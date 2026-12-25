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

/// A shop artist is joined when an album of its page is a release of exactly one
/// MusicBrainz artist of its name, and left when it is one of two.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_shop_artist_that_its_albums_prove_is_joined() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let id = |n: u32| format!("00000000-0000-7000-8000-{n:012}");
    let item = |n: u32, kind: &str, title: &str| format!("({n},'{}','{kind}','{title}')", id(n));
    let items = [
        item(1, "artist", "Echo"),
        item(2, "artist", "Echo"),
        item(3, "artist", "Echo"),
        item(4, "artist", "Reed"),
        item(5, "artist", "Reed"),
        item(11, "release", "Harbour"),
        item(12, "release", "Lanterns"),
        item(21, "release", "Harbour"),
        item(22, "release", "Lanterns"),
        item(6, "artist", "Mira"),
        item(7, "artist", "Mira"),
        item(8, "artist", "Mira"),
        item(13, "release", "Tides"),
        item(14, "release", "Dunes"),
        item(23, "release", "Tides"),
        item(24, "release", "Dunes"),
    ]
    .join(",");
    // 3 is the shop's Echo and holds what only 2 released; the shop's Reed, 5,
    // shares only a title with one of 4's. The page of the shop's Mira, 8, holds
    // a release of each of the two others.
    db.sql(&format!(
        "INSERT INTO heya.items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES {items};
         INSERT INTO heya.artists(item_id) SELECT id FROM heya.items WHERE kind='artist';
         INSERT INTO heya.musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM heya.items WHERE id IN (1,2,4,6,7,11,12,13,14);
         INSERT INTO heya.artist_credits(id) OVERRIDING SYSTEM VALUE VALUES (2),(3),(4),(5),(6),(7),(8);
         INSERT INTO heya.artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT c,c,0,'-' FROM unnest(ARRAY[2,3,4,5,6,7,8]) c;
         INSERT INTO heya.releases(item_id,artist_credit_id,barcode) VALUES
             (11,2,'886443017559'),(12,4,NULL),(21,3,'0886443017559'),(22,5,NULL),
             (13,6,'886443000013'),(14,7,'886443000014'),(23,8,'886443000013'),(24,8,'886443000014');
         INSERT INTO heya.external_ids(item_id,kind,provider,value) VALUES
             (3,'artist','deezer','7'),(5,'artist','deezer','9'),(8,'artist','deezer','11');
         INSERT INTO heya.artwork(item_id,provider,type,url)
             VALUES(3,'deezer','poster','https://example.test/echo');
         UPDATE heya.items SET image_id=(SELECT id FROM heya.artwork WHERE item_id=3) WHERE id=3;
         INSERT INTO heya.shop_albums(provider,album,page,release_id,tracks) VALUES
             ('deezer','1','7',21,9),('deezer','2','9',22,1),
             ('deezer','3','11',23,8),('deezer','4','11',24,7)"
    ))
    .await;
    let said = service.cli(&["join-shop-artists"]).await;
    // With what proves it.
    let row = "Echo\tdeezer\t7\t1\t1\tHarbour\tHarbour\t\t\tbarcode\t";
    assert!(said.contains(row), "{said}");
    assert!(!said.contains("Reed"), "{said}");
    assert!(!said.contains("Mira"), "{said}");
    assert_eq!(db.sql("SELECT count(*) FROM heya.item_merges").await, "0");

    let rows = tempfile::tempdir().unwrap();
    let only = rows.path().join("only");
    std::fs::write(&only, format!("{}\n", id(5))).unwrap();
    let said = service
        .cli(&["join-shop-artists", "--only", only.to_str().unwrap()])
        .await;
    assert!(!said.contains("Echo"), "{said}");
    let into = rows.path().join("run");
    service
        .cli(&["join-shop-artists", "--apply", into.to_str().unwrap()])
        .await;
    assert_eq!(
        db.sql("SELECT string_agg(old_uuid||' '||new_uuid,',') FROM heya.item_merges")
            .await,
        format!("{} {}", id(3), id(2))
    );
    // The artist had no picture and takes the shop's, until the pair is put back.
    let picture = "SELECT coalesce((SELECT a.url FROM heya.items i JOIN heya.artwork a
         ON a.id=i.image_id AND a.item_id=i.id WHERE i.id=2),'none')";
    assert_eq!(db.sql(picture).await, "https://example.test/echo");
    let saved = std::fs::read_to_string(into.join(format!("{}.json", id(3)))).unwrap();
    let restore = std::fs::read_to_string(into.join("restore.sql")).unwrap();
    db.sql(&format!(
        "SELECT set_config('heya.pair',$pair${saved}$pair$,false);\n{restore}"
    ))
    .await;
    assert_eq!(db.sql(picture).await, "none");
    assert_eq!(
        db.sql("SELECT count(*) FROM heya.items WHERE id=3").await,
        "1"
    );
}
