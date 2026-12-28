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
    let pg = Postgres::start().await;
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
    let pg = Postgres::start().await;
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
    let pg = Postgres::start().await;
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
    let pg = Postgres::start().await;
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
        for link in page["links"].as_array().unwrap() {
            assert_eq!(link["source"], "musicbrainz", "{link}");
        }
    }
}

/// The media server binds a file by the TVDB episode ID that it states. It
/// reads these links, so their shape is held here: real rows of Firefly, whose
/// last episodes TMDb has as specials.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_placement_link_gives_the_tvdb_id_and_place() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "placements"]).await;
    let show = "01a2a3ab-b6a1-7b4d-bebe-43163314ebc3";
    // uuid, title, date, TMDb season and number, TMDb, TVDB, TVDB season, number, absolute
    let episodes = [
        (
            "01a2ac7f-9698-7c96-b36c-1adb1c9f3424",
            "Trash",
            "2003-06-28",
            0,
            1,
            4257250,
            298002,
            1,
            13,
            11,
        ),
        (
            "01a2ac7f-9699-7107-87ef-f04ef91e1cee",
            "The Message",
            "2003-07-15",
            0,
            2,
            4257251,
            298003,
            1,
            14,
            12,
        ),
        (
            "01a2ac7f-9699-720e-b89a-d1fe9e6b9674",
            "Heart of Gold",
            "2003-08-19",
            0,
            3,
            4257252,
            298001,
            1,
            12,
            13,
        ),
        (
            "01a2a3b6-a835-7b86-aab0-1c6a30a04cf5",
            "The Train Job",
            "2002-09-20",
            1,
            1,
            1048594,
            297989,
            1,
            1,
            2,
        ),
        (
            "01a2a3b6-a93c-7a63-81a1-afd117724b39",
            "Bushwhacked",
            "2002-09-27",
            1,
            2,
            1048595,
            297990,
            1,
            2,
            3,
        ),
    ];
    let mut sql = format!(
        "INSERT INTO items(uuid,kind,title,date) VALUES('{show}','show','Firefly','2002-09-20');
         INSERT INTO shows(item_id,anime) SELECT id,false FROM items WHERE uuid='{show}';
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,kind,p,v FROM items,(VALUES('tmdb','1437'),('tvdb','78874')) x(p,v)
             WHERE uuid='{show}';"
    );
    for season in 0..2 {
        sql += &format!(
            "INSERT INTO items(uuid,kind,title) VALUES(gen_random_uuid(),'season','Season {season}');
             INSERT INTO seasons(item_id,show_id,number) SELECT i.id,s.id,{season}
                 FROM items i,items s WHERE i.title='Season {season}' AND s.uuid='{show}';"
        );
    }
    for (id, title, date, season, number, tmdb, tvdb, aired, place, absolute) in episodes {
        sql += &format!(
            "INSERT INTO items(uuid,kind,title,date) VALUES('{id}','episode','{title}','{date}');
             INSERT INTO episodes(item_id,season_id,number) SELECT i.id,s.item_id,{number}
                 FROM items i,seasons s WHERE i.uuid='{id}' AND s.number={season};
             INSERT INTO external_ids(item_id,kind,provider,value)
                 SELECT id,kind,p,v FROM items,(VALUES('tmdb','{tmdb}'),('tvdb','{tvdb}')) x(p,v)
                 WHERE uuid='{id}';
             INSERT INTO episode_numbers(episode_id,ordering,season,number,provider)
                 SELECT id,o,n,v,'tvdb' FROM items,
                     (VALUES('tvdb',{aired},'{place}'),('tvdb absolute',0,'{absolute}')) x(o,n,v)
                 WHERE uuid='{id}';"
        );
    }
    db.sql(&sql).await;
    let running = service.start("serve").await;
    let path = format!("/v1/catalog/{show}/links?relation=placement");
    let page = running.api().authenticated(&token, &path, 200).await;
    let links = page["links"].as_array().unwrap();
    assert_eq!(links.len(), 5, "{page}");
    for link in links {
        // No source, and the target by TMDb: TVDB's ID is beside it.
        assert!(link["source"].is_null(), "{link}");
        assert_eq!(link["target"]["scheme"], "tmdb", "{link}");
        let row = episodes
            .iter()
            .find(|e| link["entity_id"] == e.0)
            .expect("an episode of the rows");
        assert_eq!(link["external_ids"]["tvdb"], row.6.to_string(), "{link}");
        let place = link["placements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["scheme"] == "tvdb")
            .unwrap();
        assert_eq!(place["season"], row.7, "{link}");
        assert_eq!(place["episode"], row.8.to_string(), "{link}");
    }
    if let Ok(out) = std::env::var("HEYA_FIXTURE_OUT") {
        std::fs::write(out, serde_json::to_vec_pretty(&page).unwrap()).unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn genres_count_their_titles_and_list_the_newest_first() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(uuid,kind,title,date) VALUES
             ('00000000-0000-4000-8000-000000000001','movie','Harbour','2019'),
             ('00000000-0000-4000-8000-000000000002','show','Harbour Tales','2021'),
             ('00000000-0000-4000-8000-000000000003','show','Paper Moon Crew','2020'),
             ('00000000-0000-4000-8000-000000000004','album','Old Tide','1990'),
             ('00000000-0000-4000-8000-000000000005','album','New Tide','2015-02'),
             ('00000000-0000-4000-8000-000000000006','artist','Someone',NULL),
             ('00000000-0000-4000-8000-000000000007','song','Tide',NULL);
         INSERT INTO movies(item_id) SELECT id FROM items WHERE kind='movie';
         INSERT INTO shows(item_id,anime) SELECT id,title='Paper Moon Crew' FROM items
             WHERE kind='show';
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO artist_credits(id) VALUES(1000000);
         INSERT INTO albums(item_id,artist_credit_id) SELECT id,1000000 FROM items
             WHERE kind='album';
         INSERT INTO genres(type,name) VALUES('genre','Seafaring');
         INSERT INTO genres(type,name,musicbrainz_id)
             VALUES('genre','harbour jazz',gen_random_uuid());
         INSERT INTO item_genres(item_id,genre_id,provider)
             SELECT i.id,g.id,'tmdb' FROM items i JOIN genres g ON
                 (g.name='Seafaring')=(i.kind IN ('movie','show'))
             WHERE g.name IN ('Seafaring','harbour jazz');",
    )
    .await;
    db.sql("INSERT INTO songs(item_id,explicit) SELECT id,'explicit' FROM items WHERE kind='song'")
        .await;
    let token = service.cli(&["client", "add", "lists"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let [album, song] = [5, 7].map(|n| format!("00000000-0000-4000-8000-00000000000{n}"));
    let asked = json!({"ids":[album, song]});
    let explicit = api.post(&token, "/v1/catalog/explicit", &asked, 200).await;
    assert_eq!(explicit, json!([song]));
    let titles = async |path: &str| {
        let body = api.get(path, 200).await.json();
        let names: Vec<String> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["title"].as_str().unwrap().to_owned())
            .collect();
        names
    };
    for (group, count) in [
        ("", 3),
        ("?group=movies", 1),
        ("?group=tv", 1),
        ("?group=anime", 1),
    ] {
        let found = api.get(&format!("/v1/genres{group}"), 200).await.json();
        assert_eq!(
            found["items"],
            json!([{"name":"Seafaring","titles":count}]),
            "{group}"
        );
    }
    let music = api.get("/v1/genres?group=music", 200).await.json();
    assert_eq!(music["items"][0]["name"], "harbour jazz");
    assert_eq!(
        titles("/v1/genres/titles?genre=seafaring").await,
        ["Harbour Tales", "Paper Moon Crew", "Harbour"]
    );
    assert_eq!(
        titles("/v1/genres/titles?genre=Harbour%20Jazz&group=music").await,
        ["New Tide", "Old Tide", "Someone"]
    );
    assert_eq!(
        titles("/v1/genres/titles?genre=harbour%20jazz&group=music&limit=1&offset=1").await,
        ["Old Tide"]
    );
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_album_is_found_with_its_artist_and_the_known_one_comes_first() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // Two have a "Slow Tide". The one of The Lanterns came out twice and is
    // filed under its title in another language.
    db.sql(
        "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES
             (1,'00000000-0000-4000-8000-000000000001','artist','The Lanterns'),
             (2,'00000000-0000-4000-8000-000000000002','artist','Moth'),
             (3,'00000000-0000-4000-8000-000000000003','album','Langsame Flut'),
             (4,'00000000-0000-4000-8000-000000000004','album','Slow Tide'),
             (5,'00000000-0000-4000-8000-000000000005','album','Harbour'),
             (6,'00000000-0000-4000-8000-000000000006','album','Lanterns at the Harbour'),
             (7,'00000000-0000-4000-8000-000000000007','release','Langsame Flut'),
             (8,'00000000-0000-4000-8000-000000000008','release','Slow Tide'),
             (9,'00000000-0000-4000-8000-000000000009','album','Harbour'),
             (10,'00000000-0000-4000-8000-000000000010','album','Moth - Harbour');
         UPDATE items SET votes=5 WHERE id=9;
         INSERT INTO artists(item_id) VALUES(1),(2);
         INSERT INTO titles(item_id,provider,type,title) VALUES
             (1,'musicbrainz','alias','Lanterns'),(3,'musicbrainz','alias','Slow Tide');
         INSERT INTO artist_credits(id) OVERRIDING SYSTEM VALUE VALUES(1),(2);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
             VALUES(1,1,0,'The Lanterns'),(2,2,0,'Moth');
         INSERT INTO albums(item_id,artist_credit_id) VALUES(3,1),(4,2),(5,1),(6,2),(9,2),(10,1);
         INSERT INTO releases(item_id,album_id,artist_credit_id) VALUES(7,3,1),(8,3,1);",
    )
    .await;
    let search = async |query: &str| -> Vec<String> {
        let hits = service
            .json(&["catalog", "search", query, "--kind", "release_group"])
            .await;
        let id = |hit: &Value| hit["id"].as_str().unwrap()[35..].to_owned();
        hits.as_array().unwrap().iter().map(id).collect()
    };
    assert_eq!(search("Slow Tide").await, ["3", "4"]);
    // In either order, by another name of the artist, and with a dash.
    assert_eq!(search("The Lanterns Harbour").await, ["5", "6", "0"]);
    // The known album comes before a cover that has both names in its title.
    assert_eq!(search("Moth - Harbour").await, ["9", "0", "6"]);
    assert_eq!(search("slow tide lanterns").await, ["3"]);
    // Not the albums of somebody else, and nothing by the artist alone.
    assert_eq!(search("Moth Slow Tide").await, ["4"]);
    assert!(search("Moth Langsame").await.is_empty());
}
