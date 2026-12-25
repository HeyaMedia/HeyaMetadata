//! The lists of an artist's document hold what its page shows.

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_artist_lists_types_relationships_and_its_chart() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "lists"]).await;
    // A shop's chart of two songs, the second of them first.
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(
        json!({"data":[
            {"id":902,"title":"Zephyr","duration":157,"artist":{"id":900,"name":"Someone"}},
            {"id":901,"title":"Anchor","duration":181,"artist":{"id":900,"name":"Someone"}}
        ]})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let chart: String = gzip
        .finish()
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let artist = "00000000-0000-4000-8000-000000000001";
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('{artist}','artist','Someone'),
             ('00000000-0000-4000-8000-000000000002','album','Tide'),
             ('00000000-0000-4000-8000-000000000003','artist','Another');
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO terms(id,family,code,name) VALUES(30000,'album type','album','Album');
         INSERT INTO artist_credits(id) VALUES(1000000);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT 1000000,id,0,'Someone' FROM items WHERE title='Someone';
         INSERT INTO albums(item_id,artist_credit_id,type_id)
             SELECT id,1000000,30000 FROM items WHERE kind='album';
         INSERT INTO link_types(id,from_kind,to_kind,musicbrainz_id,name)
             VALUES(1,'artist','artist',gen_random_uuid(),'collaboration');
         INSERT INTO links(id,from_id,to_id,from_position,to_position,type_id)
             SELECT 1,a.id,b.id,1,1,1 FROM items a, items b
             WHERE a.title='Someone' AND b.title='Another';
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'artist','deezer','900' FROM items WHERE title='Someone';
         INSERT INTO websites(item_id,provider,type,url)
             SELECT id,'musicbrainz','streaming','https://music.apple.com/us/artist/555'
             FROM items WHERE title='Someone';
         INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-4000-8000-000000000004','release','Tide'),
             ('00000000-0000-4000-8000-000000000005','song','Anchor Stone');
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE kind IN ('release','song');
         INSERT INTO releases(item_id) SELECT id FROM items WHERE kind='release';
         INSERT INTO songs(item_id) SELECT id FROM items WHERE kind='song';
         INSERT INTO discs(id,release_id,position,track_count)
             SELECT 1000000,id,1,1 FROM items WHERE kind='release';
         INSERT INTO tracks(release_id,disc_id,song_id,position)
             SELECT r.id,1000000,s.id,1 FROM items r, items s
             WHERE r.kind='release' AND s.kind='song' AND s.title='Anchor Stone';
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,'deezer','top_tracks','900/top','ready' FROM items WHERE title='Someone';
         INSERT INTO answers(source_id,checksum,body)
             SELECT id,decode(repeat('00',32),'hex'),'\\x{chart}'::bytea FROM sources;"
    ))
    .await;
    service.cli(&["reparse", "--provider", "deezer"]).await;
    let running = service.start("serve").await;
    let list = async |relation: &str| -> Vec<Value> {
        let path = format!("/v1/catalog/{artist}/links?relation={relation}");
        let page = running.api().authenticated(&token, &path, 200).await;
        page["links"].as_array().unwrap().clone()
    };
    let path = format!("/v1/catalog/{artist}");
    let page = running.api().authenticated(&token, &path, 200).await;
    assert_eq!(page["record"]["ids"]["apple"], "555", "{page}");
    assert_eq!(page["record"]["ids"]["deezer"], "900", "{page}");
    let path = "/v1/catalog/00000000-0000-4000-8000-000000000005/links?relation=release";
    let page = running.api().authenticated(&token, path, 200).await;
    assert_eq!(page["links"][0]["title"], "Tide", "{page}");
    let albums = list("release_group").await;
    assert_eq!(albums[0]["release_type"], "Album", "{albums:?}");
    let related = list("artist").await;
    assert_eq!(related[0]["title"], "Another", "{related:?}");
    assert_eq!(related[0]["role"], "collaboration", "{related:?}");
    let chart = list("top_track").await;
    let titles: Vec<&str> = chart.iter().filter_map(|l| l["title"].as_str()).collect();
    assert_eq!(titles, ["Zephyr", "Anchor"], "{chart:?}");
}
