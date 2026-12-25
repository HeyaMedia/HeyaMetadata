//! The pages of albums are read from the kept answers of the shops.

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use std::io::Write;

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
    // An answer that names no artist adds nothing.
    let empty = kept(json!({"id":13}));
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-4000-8000-000000000091','release','One'),
             ('00000000-0000-4000-8000-000000000092','release','Two'),
             ('00000000-0000-4000-8000-000000000093','release','Three');
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,p,'release',k,'ready' FROM items JOIN (VALUES
                 ('One','deezer','11'),('Two','apple','12'),('Three','deezer','13')) v(t,p,k)
                 ON v.t=title;
         INSERT INTO answers(source_id,checksum,body)
             SELECT id,decode(repeat('00',32),'hex'),CASE key WHEN '11' THEN {deezer}::bytea
                 WHEN '12' THEN {apple}::bytea ELSE {empty}::bytea END FROM sources;"
    ))
    .await;
    let noted =
        "SELECT string_agg(provider||':'||album||':'||page||':'||tracks, ',' ORDER BY album)
                 FROM shop_albums";
    service.cli(&["shop-pages", "--limit", "1"]).await;
    assert_eq!(db.sql(noted).await.trim(), "deezer:11:900:3");
    // The next run goes on where this one stopped.
    service.cli(&["shop-pages"]).await;
    assert_eq!(db.sql(noted).await.trim(), "deezer:11:900:3,apple:12:901:1");
}
