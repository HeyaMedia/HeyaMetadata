//! The pages of albums are read from the kept answers of the shops.

use axum::{Json, response::IntoResponse};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use std::io::Write;

use super::fixtures::Movies;
use super::support::{Postgres, Service};

/// An answer as the service keeps it, as a `bytea` literal.
fn kept(answer: Value) -> String {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(answer.to_string().as_bytes()).unwrap();
    let hex: String = gzip
        .finish()
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("'\\x{hex}'")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_pages_of_kept_album_answers_are_noted_once() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let deezer = kept(json!({"id":11,"artist":{"id":900},"nb_tracks":3}));
    let apple = kept(json!({"results":[
        {"wrapperType":"collection","collectionId":12,"artistId":901,"trackCount":1}]}));
    // The list of an Apple artist page. Its rows name their artist.
    let row = |id: u64| {
        json!({"wrapperType":"collection","collectionId":id,"collectionName":"Listed",
            "artistId":901,"artistName":"Store Artist","trackCount":5})
    };
    let list = kept(json!({"results":[
        {"wrapperType":"artist","artistId":901,"artistName":"Store Artist"}, row(12), row(77)]}));
    // An answer that names no artist adds nothing.
    let empty = kept(json!({"id":13}));
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-4000-8000-000000000091','release','One'),
             ('00000000-0000-4000-8000-000000000092','release','Two'),
             ('00000000-0000-4000-8000-000000000093','release','Three'),
             ('00000000-0000-4000-8000-000000000094','release','Four'),
             ('00000000-0000-4000-8000-000000000095','release','Listed'),
             ('00000000-0000-4000-8000-000000000096','artist','Store Artist');
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'release','apple','77' FROM items WHERE title='Listed';
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,'apple','artist','901','ready' FROM items WHERE title='Store Artist';
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,p,'release',k,'ready' FROM items JOIN (VALUES
                 ('One','deezer','11'),('Two','apple','12'),('Three','deezer','13'),('Four','deezer','10')) v(t,p,k)
                 ON v.t=title;
         INSERT INTO answers(source_id,checksum,body)
             SELECT id,decode(repeat('00',32),'hex'),CASE key WHEN '11' THEN {deezer}::bytea
                 WHEN '12' THEN {apple}::bytea WHEN '901' THEN {list}::bytea
                 WHEN '10' THEN '\\x0001'::bytea ELSE {empty}::bytea END FROM sources;"
    ))
    .await;
    let noted =
        "SELECT string_agg(provider||':'||album||':'||page||':'||coalesce(tracks::text,'-'), ',' ORDER BY album)
                 FROM shop_albums";
    service.cli(&["shop-pages", "--limit", "1"]).await;
    assert_eq!(db.sql(noted).await.trim(), "deezer:11:900:3");
    // The next run goes on where this one stopped.
    service.cli(&["shop-pages"]).await;
    assert_eq!(
        db.sql(noted).await.trim(),
        "deezer:11:900:3,apple:12:901:1,apple:77:901:-"
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_fetched_album_notes_its_page() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    for path in ["/search/album", "/search"] {
        stub.request_route(path, |_, _| {
            Json(json!({"total":0,"data":[],"resultCount":0,"results":[]})).into_response()
        });
    }
    stub.document(
        "/album/901",
        json!({"id":901,"title":"Store Release","nb_tracks":2,"release_date":"2024-03-01",
            "record_type":"album","artist":{"id":900,"name":"Store Artist"},
            "tracks":{"data":[]}}),
    );
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "scanner"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    // A lookup by the store's album number fetches the record of the album.
    let body = json!({"key":uuid::Uuid::new_v4(),"sections":[],"evidence":{
        "kind":"release","ids":{"deezer":"901"}}});
    api.send(
        api.request(reqwest::Method::POST, "/v1/lookups", Some(&token))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string()),
        202,
    )
    .await;
    let noted = "SELECT coalesce(string_agg(provider||':'||album||':'||page||':'||tracks, ','), '')
                 FROM shop_albums";
    for _ in 0..150 {
        if db.sql(noted).await.trim() == "deezer:901:900:2" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        db.sql(noted).await.trim(),
        "deezer:901:900:2",
        "asked {:?}; sources {}; lookups {}",
        ["/search/album", "/search", "/album/901"].map(|path| stub.count(path)),
        db.sql("SELECT string_agg(provider||' '||section||' '||key||' '||state||' '||coalesce(error,''),'; ') FROM sources").await,
        db.sql("SELECT string_agg(state||' '||coalesce(error,'')||' '||text,'; ') FROM lookups").await,
    );
    worker.stop().await;
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_listed_store_album_moves_and_comes_back() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO artist_credits(id) VALUES (1000000);
         INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-7000-8000-000000000001','release','Shop Album'),
             ('00000000-0000-4000-8000-000000000002','artist','Same Name'),
             ('00000000-0000-4000-8000-000000000003','artist','Same Name');
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         -- As most MusicBrainz records, with no row in external_ids.
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE kind='artist';
         INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-3000-8000-000000000004','release','Old Record');
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE title='Old Record';
         INSERT INTO releases(item_id,artist_credit_id)
             SELECT id,1000000 FROM items WHERE title='Old Record';
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT 1000000,id,0,'Same Name (printed)' FROM items
             WHERE uuid='00000000-0000-4000-8000-000000000002';
         INSERT INTO releases(item_id,artist_credit_id)
             SELECT id,1000000 FROM items WHERE title='Shop Album';",
    )
    .await;
    let owner = "SELECT right(a.uuid::text,1)||' '||n.name FROM releases r
         JOIN items i ON i.id=r.item_id AND i.title='Shop Album'
         JOIN artist_credit_names n USING(artist_credit_id) JOIN items a ON a.id=n.artist_id";
    let folder = std::env::temp_dir().join(format!("heya-move-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&folder).unwrap();
    let (list, before) = (folder.join("list"), folder.join("before"));
    std::fs::write(
        &list,
        "# read by hand\n00000000-0000-7000-8000-000000000001 00000000-0000-4000-8000-000000000003\n",
    )
    .unwrap();
    let list = list.to_str().unwrap();
    service.cli(&["move-albums", list]).await;
    assert_eq!(db.sql(owner).await.trim(), "2 Same Name (printed)");

    let saved = before.to_str().unwrap();
    service.cli(&["move-albums", list, "--apply", saved]).await;
    assert_eq!(db.sql(owner).await.trim(), "3 Same Name (printed)");
    assert_eq!(
        db.sql("SELECT count(*) FROM changes WHERE action='changed'")
            .await
            .trim(),
        "3"
    );

    // A MusicBrainz release on a list is refused, and every bad line is named.
    let bad = folder.join("bad");
    std::fs::write(
        &bad,
        "00000000-0000-3000-8000-000000000004 00000000-0000-4000-8000-000000000003
         00000000-0000-7000-8000-000000000001 00000000-0000-7000-8000-000000000001\n",
    )
    .unwrap();
    let refused = service
        .cli_output(&["move-albums", bad.to_str().unwrap()])
        .await;
    assert!(!refused.status.success());
    let said = [refused.stdout, refused.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    for line in [
        "000000000004 is not a store",
        "is not a MusicBrainz artist",
        "2 lines fail",
    ] {
        assert!(said.contains(line), "{line}: {said}");
    }

    service.cli(&["move-albums", "--back", saved]).await;
    assert_eq!(db.sql(owner).await.trim(), "2 Same Name (printed)");
    std::fs::remove_dir_all(folder).unwrap();
}
