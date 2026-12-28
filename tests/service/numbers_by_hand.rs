use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::json;

use super::support::{Postgres, Service};

/// People type the numbers of TMDB at TVDB by hand, and some lack their end.
/// Such a number belongs to another series, so the record does not take it.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_series_keeps_its_number_at_tmdb() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','Known'),(2,'show','Both'),(3,'show','New');
         INSERT INTO shows(item_id,anime) SELECT generate_series(1,3),false ON CONFLICT DO NOTHING;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(1,'show','tmdb','92172'),
           (2,'show','tvdb','8'),(3,'show','tvdb','9')",
    )
    .await;
    for (item, tvdb, numbers) in [
        (1, 7, vec!["9217"]),
        (2, 8, vec!["129637", "12963"]),
        (3, 9, vec!["400"]),
    ] {
        let remote: Vec<_> = numbers
            .iter()
            .map(|id| json!({"id": id, "type": 12, "sourceName": "TheMovieDB.com"}))
            .collect();
        let body = json!({"data": {"id": tvdb, "name": "A Show", "remoteIds": remote}});
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(body.to_string().as_bytes()).unwrap();
        let body = hex::encode(gzip.finish().unwrap());
        db.sql(&format!(
            "WITH s AS (INSERT INTO sources(item_id,provider,section,key,state)
                VALUES({item},'tvdb','tv','{tvdb}','ready') RETURNING id)
             INSERT INTO answers(source_id,checksum,body)
             SELECT id,sha256('{body}'),decode('{body}','hex') FROM s"
        ))
        .await;
    }
    service.cli(&["reparse", "--provider", "tvdb"]).await;
    assert_eq!(
        db.sql(
            "SELECT string_agg(item_id||':'||value,' ' ORDER BY item_id,value)
             FROM external_ids WHERE provider='tmdb'"
        )
        .await,
        "1:92172 2:129637 3:400"
    );
}
