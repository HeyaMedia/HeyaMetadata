//! The versions, remixes and samples of a song, and where a record was made.
use serde_json::{Value, json};

use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_song_names_its_original_its_covers_and_its_samples() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "families"]).await;
    // Harbor by Ann in 1971, covered by Ben in 1995 and sampled by Cid.
    db.sql(
        "INSERT INTO items(uuid,kind,title,date)
             SELECT ('00000000-0000-4000-8000-0000000000'||n)::uuid,kind::item_kind,title,date
             FROM (VALUES (11,'artist','Ann',NULL),(12,'artist','Ben',NULL),(13,'artist','Cid',NULL),
                 (21,'song','Harbor',NULL),(22,'song','Harbor (Ben)',NULL),(23,'song','Tide',NULL),
                 (31,'work','Harbor',NULL),(41,'release','First','1971-05-01'),(42,'release','Second','1995'),
                 (51,'place','Low Room',NULL),(52,'area','Smalltown',NULL),(61,'label','Quay',NULL)) v(n,kind,title,date)
             ORDER BY n;
         INSERT INTO musicbrainz_updates(sequence,snapshot) VALUES(1,true);
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credits(id) VALUES(1000001),(1000002),(1000003);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT c.id,i.id,0,i.title FROM (VALUES (1000001,'Ann'),(1000002,'Ben'),(1000003,'Cid')) c(id,name)
             JOIN items i ON i.title=c.name;
         INSERT INTO songs(item_id,artist_credit_id)
             SELECT i.id,c.id FROM (VALUES ('Harbor',1000001),('Harbor (Ben)',1000002),('Tide',1000003)) c(title,id)
             JOIN items i ON i.title=c.title AND i.kind='song';
         INSERT INTO works(item_id) SELECT id FROM items WHERE kind='work';
         INSERT INTO releases(item_id) SELECT id FROM items WHERE kind='release';
         INSERT INTO discs(id,release_id,position,track_count)
             SELECT 1000000+id,id,1,1 FROM items WHERE kind='release';
         INSERT INTO tracks(release_id,disc_id,song_id,position)
             SELECT r.id,1000000+r.id,s.id,1 FROM (VALUES ('First','Harbor'),('Second','Harbor (Ben)')) v(r,s)
             JOIN items r ON r.title=v.r JOIN items s ON s.title=v.s AND s.kind='song';
         INSERT INTO labels(item_id) SELECT id FROM items WHERE kind='label';
         INSERT INTO release_labels(release_id,label_id,position,catalog_number)
             SELECT r.id,l.id,0,'Q 1' FROM items r,items l WHERE r.title='First' AND l.kind='label';
         INSERT INTO areas(item_id) SELECT id FROM items WHERE kind='area';
         INSERT INTO places(item_id,area_id) SELECT p.id,a.id FROM items p,items a WHERE p.kind='place' AND a.kind='area';
         INSERT INTO terms(id,family,code,name) VALUES(30000,'link attribute','cover','cover');
         INSERT INTO link_types(id,from_kind,to_kind,musicbrainz_id,name) VALUES
             (1,'song','work',gen_random_uuid(),'performance'),(2,'song','song',gen_random_uuid(),'samples material'),
             (3,'place','song',gen_random_uuid(),'recorded at');
         INSERT INTO links(id,from_id,to_id,from_position,to_position,type_id)
             SELECT v.id,a.id,b.id,0,0,v.t
             FROM (VALUES (1,'Harbor','song','Harbor','work',1),(2,'Harbor (Ben)','song','Harbor','work',1),
                 (3,'Tide','song','Harbor','song',2),(4,'Low Room','place','Harbor','song',3)) v(id,f,fk,t2,tk,t)
             JOIN items a ON a.title=v.f AND a.kind::text=v.fk JOIN items b ON b.title=v.t2 AND b.kind::text=v.tk;
         INSERT INTO link_details(link_id,attribute_ids) VALUES(2,ARRAY[30000]);",
    )
    .await;
    let running = service.start("serve").await;
    let id = |n: u32| json!(format!("00000000-0000-4000-8000-0000000000{n}"));
    let ask = async |path: &str, body: Value| running.api().post(&token, path, &body, 200).await;
    let song = |n: u32, title: &str, artist: u32, name: &str, year: Value, marks: Value| {
        json!({"id":id(n),"title":title,"artists":[{"id":id(artist),"name":name}],"year":year,
            "releases":i32::from(!year.is_null()),"marks":marks})
    };
    let (ann, ben, cid) = (
        song(21, "Harbor", 11, "Ann", json!(1971), json!([])),
        song(22, "Harbor (Ben)", 12, "Ben", json!(1995), json!(["cover"])),
        song(23, "Tide", 13, "Cid", Value::Null, json!([])),
    );
    let of = async |n: u32| {
        ask("/v1/catalog/song-families", json!({"recordings":[id(n)]})).await
            [id(n).as_str().unwrap()]
        .clone()
    };
    let work = |cover: bool, others: Value| json!([{"id":id(31),"title":"Harbor","cover":cover,"original":ann,"total":1,"items":others}]);
    assert_eq!(
        of(21).await,
        json!({"works":work(false, json!([ben])),"links":[{"kind":"sampled_by","total":1,"items":[cid]}]})
    );
    assert_eq!(
        of(22).await,
        json!({"works":work(true, json!([ann])),"links":[]})
    );
    assert_eq!(
        of(23).await,
        json!({"works":[],"links":[{"kind":"samples","total":1,"items":[ann]}]})
    );

    let page = ask(
        "/v1/catalog/credits",
        json!({"recordings":[id(21),id(22)],"releases":[id(41)]}),
    )
    .await;
    let at = |n: u32| id(n).as_str().unwrap().to_owned();
    assert_eq!(
        page["recordings"][at(21)]["places"],
        json!([{"role":"recorded","id":id(51),"name":"Low Room","area":false,"city":"Smalltown"}])
    );
    assert_eq!(
        page["recordings"][at(22)]["works"][0]["marks"],
        json!(["cover"])
    );
    assert_eq!(
        page["labels"][at(41)],
        json!([{"id":id(61),"name":"Quay","catalog_number":"Q 1"}])
    );
    running.stop().await;
}
