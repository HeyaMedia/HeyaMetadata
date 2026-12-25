//! The lists of an artist's document hold what its page shows.

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::support::{Postgres, Service};

/// A provider's answer as it is kept: compressed, in hex.
fn kept(answer: &Value) -> String {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(answer.to_string().as_bytes()).unwrap();
    gzip.finish()
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_artist_lists_types_relationships_and_its_chart() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "lists"]).await;
    // A shop's chart of two songs, the second of them first.
    let chart = kept(&json!({"data":[
        {"id":902,"title":"Zephyr","duration":157,"artist":{"id":900,"name":"Someone"}},
        {"id":901,"title":"Anchor","duration":181,"artist":{"id":900,"name":"Someone"}}
    ]}));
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
             SELECT id,'deezer','artist','900/top','ready' FROM items WHERE title='Someone';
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

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_show_says_where_and_when_it_is_broadcast() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "schedule"]).await;
    let show = "00000000-0000-4000-8000-000000000010";
    // A time zone that no one knows.
    let answer = kept(&json!({"id":7,"name":"Elsewhere",
        "network":{"name":"Relay","country":{"code":"JP","timezone":"Mars/Base"}},
        "schedule":{"time":"19:00","days":["Sunday"]}}));
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES('{show}','show','Harbour');
         INSERT INTO shows(item_id,anime,web_channel,channel_country,air_time,timezone)
             SELECT id,false,'Netflix','JP','19:00','Asia/Tokyo' FROM items;
         INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-4000-8000-000000000011','season','Season 1');
         INSERT INTO seasons(item_id,show_id,number)
             SELECT s.id,h.id,1 FROM items s, items h WHERE s.kind='season' AND h.kind='show';
         INSERT INTO items(uuid,kind,title,date) VALUES
             ('00000000-0000-4000-8000-000000000012','episode','Ebb','2001-12-23'),
             ('00000000-0000-4000-8000-000000000013','episode','Flood','2999-01-06'),
             ('00000000-0000-4000-8000-000000000014','episode','Silt','2024-00-00');
         INSERT INTO episodes(item_id,season_id,number)
             SELECT e.id,s.id,row_number() OVER (ORDER BY e.id) FROM items e, items s
             WHERE e.kind='episode' AND s.kind='season';
         INSERT INTO items(uuid,kind,title) VALUES
             ('00000000-0000-4000-8000-000000000015','show','Elsewhere');
         INSERT INTO shows(item_id,anime) SELECT id,false FROM items WHERE title='Elsewhere';
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'show','tvmaze','7' FROM items WHERE title='Elsewhere';
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,'tvmaze','tv','7','ready' FROM items WHERE title='Elsewhere';
         INSERT INTO answers(source_id,checksum,body)
             SELECT id,decode(repeat('00',32),'hex'),'\\x{answer}'::bytea FROM sources;"
    ))
    .await;
    service.cli(&["reparse", "--provider", "tvmaze"]).await;
    let running = service.start("serve").await;
    let elsewhere = "/v1/catalog/00000000-0000-4000-8000-000000000015";
    let page = running.api().authenticated(&token, elsewhere, 200).await;
    let broadcast = &page["record"]["detail"]["data"]["broadcast"];
    assert_eq!(broadcast["time"], "19:00", "{page}");
    assert_eq!(broadcast["timezone"], Value::Null, "{page}");
    let path = format!("/v1/catalog/{show}");
    let page = running.api().authenticated(&token, &path, 200).await;
    let series = &page["record"]["detail"]["data"];
    let broadcast = &series["broadcast"];
    assert_eq!(broadcast["web_channel"], "Netflix", "{page}");
    assert_eq!(broadcast["country"], "JP", "{page}");
    assert_eq!(broadcast["previous"]["title"], "Ebb", "{page}");
    assert_eq!(broadcast["previous"]["season"], 1, "{page}");
    let stamp = broadcast["previous"]["airstamp"].as_str().unwrap();
    assert!(stamp.starts_with("2001-12-23T10:00:00"), "{page}");
    assert_eq!(broadcast["next"]["title"], "Flood", "{page}");
    assert_eq!(series["next_air_date"], "2999-01-06", "{page}");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_chart_is_asked_for_by_the_shop_id_of_a_web_address() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // A row, an address, an address of an album, and two artists' addresses.
    let mut sql = String::new();
    for n in 1..=4 {
        sql.push_str(&format!(
            "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE
                 VALUES({n},'00000000-0000-4000-8000-00000000000{n}','artist','A{n}');"
        ));
    }
    sql.push_str(
        "INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1,'artist','deezer','11');
         INSERT INTO websites(item_id,provider,type,url) VALUES
             (2,'musicbrainz','free streaming','https://www.deezer.com/artist/22'),
             (3,'musicbrainz','free streaming','https://www.deezer.com/album/33'),
             (4,'musicbrainz','free streaming','https://www.deezer.com/artist/44'),
             (4,'musicbrainz','free streaming','https://www.deezer.com/artist/45');",
    );
    db.sql(&sql).await;
    let list = std::env::temp_dir().join(format!("chart-ids-{}.txt", std::process::id()));
    let ids: Vec<String> = (1..=4)
        .map(|n| format!("00000000-0000-4000-8000-00000000000{n}"))
        .collect();
    std::fs::write(&list, ids.join("\n")).unwrap();
    service
        .cli(&[
            "queue-artist-lists",
            "--list",
            list.to_str().unwrap(),
            "--section",
            "top_tracks",
            "--per-minute",
            "600",
        ])
        .await;
    std::fs::remove_file(&list).unwrap();
    let asked = db
        .sql("SELECT string_agg(item_id||':'||key,' ' ORDER BY item_id) FROM sources")
        .await;
    assert_eq!(asked.trim(), "1:11/top 2:22/top");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_that_stands_for_no_one_lists_no_releases() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "nobody"]).await;
    let nobody = "125ec42a-7229-4250-afc5-e057484327fe";
    let someone = "00000000-0000-4000-8000-000000000001";
    db.sql(&format!(
        "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES
             (1,'{someone}','artist','Someone'),(2,'{nobody}','artist','[unknown]'),
             (3,'00000000-0000-4000-8000-000000000003','album','Together');
         INSERT INTO artists(item_id) VALUES(1),(2);
         INSERT INTO artist_credits(id) OVERRIDING SYSTEM VALUE VALUES(1);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             VALUES(1,1,1,'Someone'),(1,2,2,'[unknown]');
         INSERT INTO albums(item_id,artist_credit_id) VALUES(3,1);
         INSERT INTO musicbrainz_records(item_id,sequence) VALUES(1,0),(2,0),(3,0);"
    ))
    .await;
    let running = service.start("serve").await;
    for (artist, expected) in [(someone, 1), (nobody, 0)] {
        let path = format!("/v1/catalog/{artist}/links?relation=release_group");
        let page = running.api().authenticated(&token, &path, 200).await;
        assert_eq!(
            page["links"].as_array().unwrap().len(),
            expected,
            "{artist}"
        );
    }
}
