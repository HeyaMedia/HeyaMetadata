use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::json;

use super::support::{Database, Postgres, Service};

/// Keep an answer for an entry of the show, in place of its former one.
async fn answer(db: &Database<'_>, provider: &str, key: &str, body: &str) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(body.as_bytes()).unwrap();
    let body = hex::encode(gzip.finish().unwrap());
    db.sql(&format!(
        "DELETE FROM sources WHERE provider='{provider}' AND key='{key}';
         WITH s AS (INSERT INTO sources(item_id,provider,section,key,state)
            VALUES(1,'{provider}','anime','{key}','ready') RETURNING id)
         INSERT INTO answers(source_id,checksum,body)
         SELECT id,sha256('{body}'),decode('{body}','hex') FROM s"
    ))
    .await;
}

async fn anidb(db: &Database<'_>, entry: u32, related: &[(u32, &str)]) {
    let related: String = related
        .iter()
        .map(|(id, role)| format!("<anime id=\"{id}\" type=\"{role}\">Title {id}</anime>"))
        .collect();
    let body = format!(
        "<anime id=\"{entry}\"><type>TV Series</type><titles>\
         <title xml:lang=\"en\" type=\"main\">Entry {entry}</title></titles>\
         <relatedanime>{related}</relatedanime></anime>"
    );
    answer(db, "anidb", &format!("7/{entry}/{entry}"), &body).await;
}

async fn anilist(db: &Database<'_>, entry: u32, media: u32, liked: &[(u32, u32)]) {
    let nodes: Vec<_> = liked
        .iter()
        .map(|(id, rating)| {
            json!({"rating": rating, "mediaRecommendation":
                {"id": id, "type": "ANIME", "title": {"english": format!("Liked {id}")}}})
        })
        .collect();
    let body = json!({"data": {"Media": {"id": media, "type": "ANIME", "format": "TV",
        "title": {"english": format!("Entry {entry}")}, "recommendations": {"nodes": nodes}}}});
    let key = format!("7/{entry}/{media}");
    answer(db, "anilist", &key, &body.to_string()).await;
}

/// Each season of an anime has an answer of its own. One of them read again
/// leaves what the others say, and takes back only what it said itself.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_keeps_the_relations_of_the_others() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "relations"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(1,'show','A Show');
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1,'show','tvdb','7')",
    )
    .await;
    let read = async |provider: &str| {
        let one = ["reparse", "--provider", provider, "--item", "1"];
        service.cli(&one).await;
        db.sql(&format!(
            "SELECT string_agg(r.type||' '||i.title||coalesce(' '||r.position||' '||r.score,''),', '
                 ORDER BY r.type,i.title)
             FROM relations r JOIN items i ON i.id=r.other_id
             WHERE r.item_id=1 AND r.provider='{provider}' AND r.type<>'franchise'"
        ))
        .await
    };
    // The seasons that hold the two entries.
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE
             VALUES(2,'season','Season 1'),(3,'season','Season 2');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(2,1,1),(3,1,2);
         INSERT INTO external_ids(item_id,kind,provider,value)
             VALUES(2,'season','anidb','10'),(3,'season','anidb','20');
         INSERT INTO titles(item_id,is_primary,provider,type,title)
             VALUES(1,false,'anilist','alias','Entry 20')",
    )
    .await;
    anidb(&db, 10, &[(30, "Sequel"), (31, "Summary")]).await;
    anidb(&db, 20, &[(40, "Sequel"), (31, "Summary")]).await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Sequel Title 40, related:Summary Title 31"
    );
    let entries = "SELECT count(*) FROM relations WHERE item_id=1 AND type='franchise'";
    assert_eq!(db.sql(entries).await, "2");
    // The second entry has another sequel now. That of the first one stays.
    anidb(&db, 20, &[(41, "Sequel"), (31, "Summary")]).await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Sequel Title 41, related:Summary Title 31"
    );

    // One answer has the relations of many shows, each relation once.
    db.sql(
        "INSERT INTO relations(item_id,other_id,provider,type)
             SELECT item_id,other_id,'anilist',type FROM relations WHERE type='related:Summary'",
    )
    .await;
    // One of them is a film of the catalogue, another the second season of a show.
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(9001,'movie','A Film');
         INSERT INTO relations(item_id,other_id,provider,type,position)
             SELECT id,9001,'anime_lists','entry_of',NULL FROM items WHERE title='Title 31';
         INSERT INTO relations(item_id,other_id,provider,type,position)
             SELECT id,1,'anime_lists','entry_of',2 FROM items WHERE title='Title 30'",
    )
    .await;
    let running = service.start("serve").await;
    let show = db.sql("SELECT uuid FROM items WHERE id=1").await;
    let found = running
        .api()
        .post(
            &token,
            "/v1/catalog/anime-relations",
            &json!({"ids": [show]}),
            200,
        )
        .await;
    running.stop().await;
    db.sql("DELETE FROM relations WHERE provider='anilist' AND type='related:Summary'")
        .await;
    assert_eq!(found[0]["id"], show.as_str());
    let mut said: Vec<_> = found[0]["related"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            format!(
                "{} {}",
                r["relation"].as_str().unwrap(),
                r["title"].as_str().unwrap()
            )
        })
        .collect();
    said.sort();
    let record = |title: &str| {
        let all = found[0]["related"].as_array().unwrap();
        all.iter().find(|r| r["title"] == title).unwrap()["record"].clone()
    };
    assert_eq!(record("Title 31")["title"], "A Film");
    assert_eq!(record("Title 30")["season"], 2);
    assert!(record("Title 41").is_null());
    assert_eq!(
        said,
        ["Sequel Title 30", "Sequel Title 41", "Summary Title 31"]
    );

    // An entry that is withdrawn takes only what no other names.
    db.sql("DELETE FROM sources WHERE key='7/20/20'").await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Summary Title 31"
    );

    anilist(&db, 10, 100, &[(500, 9), (501, 8)]).await;
    anilist(&db, 20, 200, &[(502, 7), (500, 3)]).await;
    let liked =
        "recommendation Liked 500 1 9, recommendation Liked 501 2 8, recommendation Liked 502 1 7";
    assert_eq!(read("anilist").await, liked);
    // The first season's name is the show's too, that of the second is not.
    let names = "SELECT string_agg(i.id||' '||t.title,', ' ORDER BY i.id,t.title)
         FROM titles t JOIN items i ON i.id=t.item_id
         WHERE i.id IN (1,2,3) AND t.provider='anilist'";
    assert_eq!(db.sql(names).await, "1 Entry 10, 2 Entry 10, 3 Entry 20");
    // So it is where TheXEM splits the show. Those seasons count below zero.
    db.sql(
        "UPDATE seasons SET number=-number WHERE show_id=1;
         DELETE FROM titles WHERE provider='anilist';
         INSERT INTO titles(item_id,is_primary,provider,type,title)
             VALUES(1,true,'anilist','translation','Entry 20')",
    )
    .await;
    assert_eq!(read("anilist").await, liked);
    assert_eq!(db.sql(names).await, "1 Entry 10, 2 Entry 10, 3 Entry 20");
    // Without news nothing is written, whichever entry is read last.
    db.sql("UPDATE items SET changed_at='2020-01-01' WHERE id=1")
        .await;
    assert_eq!(read("anilist").await, liked);
    read("anidb").await;
    let told = "SELECT changed_at>'2020-01-01' FROM items WHERE id=1";
    assert_eq!(db.sql(told).await, "f");
}

/// Each entry numbers its specials from one, and lists openings and trailers
/// beside them. None of them takes the place of another.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_specials_of_two_entries_stay_apart() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // TMDB lists season 1 and the first special. It counts season 3 on in season 1.
    db.sql(
        "ALTER TABLE items ALTER COLUMN id RESTART WITH 100;
         INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','A Show',NULL),(2,'season','Season 1',NULL),(3,'season','Specials',NULL),
           (4,'season','Season 2',NULL),(5,'episode','One','2020-01-01'),
           (6,'episode','The Special','2020-05-01'),(7,'season','Season 3',NULL),
           (8,'episode','Two','2022-01-01'),(9,'episode','Three','2022-01-08');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(2,1,1),(3,1,0),(4,1,2),(7,1,3);
         INSERT INTO episodes(item_id,season_id,number) VALUES(5,2,1),(6,3,1),(8,2,2),(9,2,3);
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(2,'season','anidb','10'),(4,'season','anidb','20'),(7,'season','anidb','30'),
           (8,'episode','tmdb','501'),(9,'episode','tmdb','502'),
           (5,'episode','tmdb','500'),(6,'episode','tmdb','600')",
    )
    .await;
    // (ID, type, number, date, title)
    let entry = async |id: u32, list: &[(u32, u8, &str, &str, &str)]| {
        let list: String = list
            .iter()
            .map(|(id, category, number, date, title)| {
                format!(
                    "<episode id=\"{id}\"><epno type=\"{category}\">{number}</epno>\
                     <airdate>{date}</airdate><title xml:lang=\"en\">{title}</title></episode>"
                )
            })
            .collect();
        let body = format!(
            "<anime id=\"{id}\"><type>TV Series</type><titles>\
             <title xml:lang=\"en\" type=\"main\">Entry {id}</title></titles>\
             <episodes>{list}</episodes></anime>"
        );
        answer(&db, "anidb", &format!("7/{id}/{id}"), &body).await;
    };
    let first = [
        (101, 1, "1", "2020-01-01", "AniDB One"),
        (102, 2, "S1", "2020-05-01", "AniDB Special"),
        (103, 2, "S2", "2020-06-01", "Second Special"),
        (104, 3, "C1", "2020-01-01", "Opening"),
        (105, 4, "T1", "2019-12-01", "Trailer"),
    ];
    let later = [
        (201, 1, "1", "2021-01-01", "Two One"),
        (202, 1, "2", "2021-01-08", "Two Two"),
        (203, 2, "S1", "2021-05-01", "Later Special"),
        (204, 3, "C2", "2021-01-01", "Ending"),
    ];
    let counted = [
        (301, 1, "1", "2022-01-01", "Three One"),
        (302, 1, "2", "2022-01-08", "Three Two"),
    ];
    let read = async || {
        service.cli(&["reparse", "--provider", "anidb"]).await;
        db.sql(
            "SELECT string_agg(coalesce(s.number||'/'||e.number,'-')||' '||i.title||' '||
                   (SELECT string_agg(x.provider||x.value,'+' ORDER BY x.provider)
                    FROM external_ids x WHERE x.item_id=i.id),', '
                   ORDER BY s.number,e.number,i.title)
             FROM items i LEFT JOIN episodes e ON e.item_id=i.id
             LEFT JOIN seasons s ON s.item_id=e.season_id WHERE i.kind='episode'",
        )
        .await
    };
    entry(10, &first).await;
    entry(20, &later).await;
    entry(30, &counted).await;
    let all = "0/1 The Special anidb102+tmdb600, 0/2 Second Special anidb103, 1/1 One anidb101+tmdb500, \
               1/2 Two tmdb501, 1/3 Three tmdb502, \
               2/1 Two One anidb201, 2/2 Two Two anidb202, \
               - Later Special anidb203";
    assert_eq!(read().await, all);
    db.sql("UPDATE items SET changed_at='2020-01-01'").await;
    assert_eq!(read().await, all);
    let told = "SELECT count(*) FROM items WHERE changed_at>'2020-01-01'";
    assert_eq!(db.sql(told).await, "0", "the same answers again");
}

/// The record of a series names its seasons, and their own pages list the
/// episodes. Each page is asked for once, whoever reads the series.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn every_season_that_a_series_names_is_queued() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "ALTER TABLE items ALTER COLUMN id RESTART WITH 100;
         INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(1,'show','A Show');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1,'show','tmdb','7')",
    )
    .await;
    let seasons: Vec<_> = (0..3)
        .map(|n| json!({"id": 70 + n, "season_number": n, "name": format!("Season {n}")}))
        .collect();
    let body = json!({"id": 7, "name": "A Show", "seasons": seasons});
    answer(&db, "tmdb", "7", &body.to_string()).await;
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    let queued = "SELECT string_agg(q.key||' '||q.section||' '||s.number||' '||q.state,', '
             ORDER BY s.number)
         FROM sources q JOIN seasons s ON s.item_id=q.item_id WHERE q.provider='tmdb'";
    let show = db.sql("SELECT uuid FROM items WHERE id=1").await;
    for _ in 0..2 {
        service.cli(&["catalog", "enrich", &show]).await;
        assert_eq!(
            db.sql(queued).await,
            "7/0 anime_season 0 waiting, 7/1 anime_season 1 waiting, 7/2 anime_season 2 waiting"
        );
    }

    // The record says so until each season has an answer, also an empty one.
    let token = service.cli(&["client", "add", "lists"]).await;
    let running = service.start("serve").await;
    let path = format!("/v1/catalog/{show}");
    let filling = async || {
        let page = running.api().authenticated(&token, &path, 200).await;
        page["record"]["filling"].clone()
    };
    assert_eq!(filling().await, true);
    db.sql("UPDATE sources SET state='ready',checked_at=now() WHERE key IN ('7/0','7/1')")
        .await;
    assert_eq!(filling().await, true);
    db.sql("UPDATE sources SET state='missing',checked_at=now() WHERE key='7/2'")
        .await;
    assert_eq!(filling().await, serde_json::Value::Null);
}

/// Day and title together, one to one in the whole show, give an episode of TMDB
/// its TVDB ID. TMDB's own page of the episode counts for more.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn day_and_title_give_a_tvdb_id() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','A Show',NULL),(3,'season','Season 1',NULL),
           (10,'episode','The Start','2020-01-01'),(11,'episode','Moved','2020-01-08'),
           (12,'episode','Twins','2020-01-15'),(13,'episode','Twins','2020-01-15'),
           (14,'episode','Episode 5','2020-01-22'),(15,'episode','Other Day','2020-01-29'),
           (16,'episode','Held','2020-02-05'),(17,'episode','Two Parts (1)','2020-02-12'),
           (18,'episode','Other Title','2020-02-19');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(3,1,1);
         INSERT INTO episodes(item_id,season_id,number)
             SELECT i,3,i-9 FROM generate_series(10,18) i;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT i,'episode','tmdb',490+i FROM generate_series(10,18) i;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(3,'season','tmdb_order','9/1'),(16,'episode','tvdb','99');
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             VALUES(3,'tmdb','anime_season','9/1','ready',now())",
    )
    .await;
    let episodes: Vec<_> = [
        (71, 1, "Start", "2020-01-02"),
        // TVDB counts it otherwise.
        (72, 9, "Moved", "2020-01-08"),
        (73, 3, "Twins", "2020-01-15"),
        (75, 5, "Episode 5", "2020-01-22"),
        (76, 6, "Other Day", "2020-03-29"),
        (77, 7, "Held", "2020-02-05"),
        (78, 8, "Two Parts (2)", "2020-02-12"),
        (79, 2, "Something Else", "2020-02-19"),
    ]
    .iter()
    .map(|(id, number, name, date)| {
        json!({"id": id, "seriesId": 7, "seasonNumber": 1, "number": number,
            "aired": date, "name": name})
    })
    .collect();
    let show = json!({"data": {"id": 7, "name": "A Show", "episodes": episodes}});
    answer(&db, "tvdb", "7", &show.to_string()).await;
    let ids = "SELECT string_agg(x.item_id||':'||x.value||':'||
             coalesce(n.season||'/'||n.number,'-'),' ' ORDER BY x.item_id)
         FROM external_ids x JOIN episodes e ON e.item_id=x.item_id AND e.item_id<=18
         LEFT JOIN episode_numbers n ON n.episode_id=x.item_id AND n.provider='tvdb'
         WHERE x.provider='tvdb'";
    service.cli(&["reparse", "--provider", "tvdb"]).await;
    // TVDB does not list 99 any more.
    assert_eq!(db.sql(ids).await, "10:71:1/1 11:72:1/9 16:77:1/7");
    db.sql("UPDATE items SET changed_at='2020-01-01'").await;
    service.cli(&["reparse", "--provider", "tvdb"]).await;
    let told = "SELECT count(*) FROM items WHERE changed_at>'2020-01-01'";
    assert_eq!(db.sql(told).await, "0", "the same answers again");

    let page = json!({"id": 501, "name": "Moved", "air_date": "2020-01-08", "episode_number": 2,
        "season_number": 1, "external_ids": {"tvdb_id": 77}});
    answer(&db, "tmdb", "9/1/2", &page.to_string()).await;
    db.sql("UPDATE sources SET item_id=11,section='anime_episode' WHERE key='9/1/2'")
        .await;
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    // TVDB's 77 is of another day and title, so somebody entered it by hand.
    assert_eq!(db.sql(ids).await, "10:71:1/1 11:72:1/9 16:77:1/7");
    let page = page
        .to_string()
        .replace("77", "78")
        .replace("2020-01-08", "2020-02-12");
    answer(&db, "tmdb", "9/1/2", &page).await;
    db.sql("UPDATE sources SET item_id=11,section='anime_episode' WHERE key='9/1/2'")
        .await;
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    assert_eq!(db.sql(ids).await, "10:71:1/1 11:78:1/8 16:77:1/7");
}

/// People entered the ID of the episode before or after on TMDB's pages. Day and
/// title of the kept TVDB answer put each back, and the pages do not undo it.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_tvdb_id_of_another_episode_goes_back_to_it() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // 10 to 12 are shifted by one, 13 and 14 swapped on one day. The ID of 15
    // has another name there and no episode that it fits better.
    db.sql(
        "INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','A Show',NULL),(3,'season','Season 1',NULL),
           (10,'episode','First','2020-01-01'),(11,'episode','Second','2020-01-08'),
           (12,'episode','Third','2020-01-15'),(13,'episode','Evening','2020-01-22'),
           (14,'episode','Night','2020-01-22'),(15,'episode','Our Name','2020-01-29');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(3,1,1);
         INSERT INTO episodes(item_id,season_id,number)
             SELECT i,3,i-9 FROM generate_series(10,15) i;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT i,'episode','tmdb',490+i FROM generate_series(10,15) i;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(3,'season','tmdb_order','9/1'),
           (11,'episode','tvdb','71'),(12,'episode','tvdb','72'),
           (13,'episode','tvdb','75'),(14,'episode','tvdb','74'),(15,'episode','tvdb','76');
         INSERT INTO titles(item_id,is_primary,provider,type,title)
             VALUES(11,true,'tvdb','translation','First');
         INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
             VALUES(11,'tvdb','tvdb',1,'1'),(12,'tvdb','tvdb',1,'2');
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             VALUES(3,'tmdb','anime_season','9/1','ready',now())",
    )
    .await;
    let episodes: Vec<_> = [
        (71, "First", "2020-01-01"),
        (72, "Second", "2020-01-08"),
        (73, "Third", "2020-01-15"),
        (74, "Evening", "2020-01-22"),
        (75, "Night", "2020-01-22"),
        (76, "Their Name", "2020-03-01"),
    ]
    .iter()
    .map(|(id, name, date)| {
        json!({"id": id, "seriesId": 7, "seasonNumber": 1, "number": id - 70,
            "aired": date, "name": name})
    })
    .collect();
    let show = json!({"data": {"id": 7, "name": "A Show", "episodes": episodes}});
    answer(&db, "tvdb", "7", &show.to_string()).await;
    service.cli(&["reparse", "--provider", "tvdb"]).await;
    let ids = "SELECT string_agg(x.item_id||':'||x.value||':'||coalesce(n.number,'-'),' '
             ORDER BY x.item_id)
         FROM external_ids x JOIN episodes e ON e.item_id=x.item_id
         LEFT JOIN episode_numbers n ON n.episode_id=x.item_id AND n.provider='tvdb'
         WHERE x.provider='tvdb'";
    let right = "10:71:1 11:72:2 12:73:3 13:74:4 14:75:5 15:76:6";
    assert_eq!(db.sql(ids).await, right);
    let names = "SELECT count(*) FROM titles WHERE provider='tvdb' AND item_id=11";
    assert_eq!(db.sql(names).await, "0", "the name came with the ID");

    for (item, name, date, tvdb) in [
        // TVDB does not list this one.
        (11, "Second", "2020-01-08", 60),
        (12, "Third", "2020-01-15", 72),
        (13, "Evening", "2020-01-22", 75),
    ] {
        let key = format!("9/1/{}", item - 9);
        let page = json!({"id": 490 + item, "name": name, "air_date": date,
            "episode_number": item - 9, "season_number": 1, "external_ids": {"tvdb_id": tvdb}});
        answer(&db, "tmdb", &key, &page.to_string()).await;
        db.sql(&format!(
            "UPDATE sources SET item_id={item},section='anime_episode' WHERE key='{key}'"
        ))
        .await;
    }
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    assert_eq!(db.sql(ids).await, right);
}

/// TVDB has episodes that TMDB lacks. They fill a place that nobody else names,
/// once TMDB has said all it knows.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_episode_that_only_tvdb_has_fills_its_place() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // Season 2 is one that TVDB splits: its first episode is 1/3 at TMDB.
    db.sql(
        "ALTER TABLE items ALTER COLUMN id RESTART WITH 100;
         INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','A Show',NULL),(2,'season','Specials',NULL),(3,'season','Season 1',NULL),
           (4,'season','Season 2',NULL),(10,'episode','One','2020-01-01'),
           (11,'episode','Two','2020-01-08'),(12,'episode','Three','2021-01-01'),
           (13,'episode','Episode 4',NULL),(14,'episode','Short 1','2020-03-01'),
           (15,'episode','TMDB Special','2020-04-01'),(5,'season','Season 3',NULL),
           (16,'episode','Five','2022-02-01'),(17,'episode','Six','2022-02-08');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(2,1,0),(3,1,1),(4,1,2),(5,1,3);
         INSERT INTO episodes(item_id,season_id,number)
             VALUES(10,3,1),(11,3,2),(12,3,3),(13,3,4),(14,2,1),(15,2,2),
                   (16,5,1),(17,5,2);
         INSERT INTO titles(item_id,is_primary,provider,type,title)
             VALUES(14,true,'anidb','main','Short 1');
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(2,'season','tmdb_order','9/0'),(3,'season','tmdb_order','9/1'),
           (5,'season','tmdb_order','9/3'),
           (4,'season','anidb','20'),(10,'episode','tmdb','500'),(10,'episode','tvdb','71'),
           (11,'episode','tmdb','501'),(12,'episode','tmdb','502'),(12,'episode','tvdb','75'),
           (14,'episode','anidb','900'),(15,'episode','tmdb','503'),
           (15,'episode','tmdb_order','9/0/2'),(11,'episode','tmdb_order','9/1/2'),
           (16,'episode','tmdb','504'),(17,'episode','tmdb','505')",
    )
    .await;
    let list = [
        (71, 1, 1, "2020-01-01", "Eins"),
        // The ID is not known yet, but the day is that of 1/2 at TMDB.
        (72, 0, 3, "2020-01-09", "Zwei"),
        (73, 1, 4, "2020-01-15", "Vier"),
        (74, 1, 5, "2020-01-22", "Fuenf"),
        (75, 2, 1, "2021-01-01", "Drei"),
        (76, 2, 2, "2021-01-08", "Split"),
        (77, 0, 1, "2020-12-01", "Der Film"),
        (78, 0, 2, "2020-12-24", "Other Special"),
        // The second part of one evening.
        (81, 1, 6, "2020-01-01", "Eins (2)"),
        // TMDB has it as a special of another date; the English name tells.
        (83, 1, 7, "2020-02-20", "Das Extra"),
        (79, 1, 8, "2999-01-01", "TBA"),
        (80, 1, 9, "", "No Date"),
        (84, 0, 4, "2020-03-20", ""),
        // Aired on other days than at TMDB, so counted by another broadcast.
        (85, 3, 1, "2021-12-01", "Cinq"),
        (86, 3, 2, "2021-12-08", "Six Six"),
        (87, 3, 3, "2021-12-15", "Sept"),
    ];
    let page = |english: bool| {
        let episodes: Vec<_> = list
            .iter()
            .map(|(id, season, number, date, name)| {
                let name = match (english, *id) {
                    (true, 83) => "The TMDB Special".to_owned(),
                    (true, _) if !name.is_empty() => format!("{name} (en)"),
                    _ => (*name).to_owned(),
                };
                json!({"id": id, "seriesId": 7, "seasonNumber": season, "number": number,
                    "aired": date, "name": name})
            })
            .collect();
        json!({"data": {"id": 7, "name": "A Show", "episodes": episodes}}).to_string()
    };
    answer(&db, "tvdb", "7/episodes/eng/0", &page(true)).await;
    answer(&db, "tvdb", "7", &page(false)).await;
    db.sql(
        "INSERT INTO terms(family,code,name) VALUES('language','en-US','English')
             ON CONFLICT DO NOTHING;
         UPDATE sources SET language_id=(SELECT id FROM terms WHERE family='language'
             AND code='en-US') WHERE key LIKE '%eng%';
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             VALUES(2,'tmdb','anime_season','9/0','ready',now()),
                   (5,'tmdb','anime_season','9/3','ready',now()),
                   (3,'tmdb','anime_season','9/1','waiting',NULL)",
    )
    .await;
    let read = async || {
        service.cli(&["reparse", "--provider", "tvdb"]).await;
        db.sql(
            "SELECT string_agg(coalesce(s.number||'/'||e.number,'-')||' '||i.title||' '||
                   coalesce((SELECT string_agg(x.provider||x.value,'+' ORDER BY x.provider)
                    FROM external_ids x WHERE x.item_id=i.id
                      AND x.provider<>'tmdb_order'),'none'),', '
                   ORDER BY s.number,e.number,i.title)
             FROM items i LEFT JOIN episodes e ON e.item_id=i.id
             LEFT JOIN seasons s ON s.item_id=e.season_id WHERE i.kind='episode'",
        )
        .await
    };
    let before = "0/1 Short 1 anidb900, 0/2 TMDB Special tmdb503, 1/1 One tmdb500+tvdb71, \
                  1/2 Two tmdb501, 1/3 Three tmdb502+tvdb75, 1/4 Episode 4 none, \
                  3/1 Five tmdb504, 3/2 Six tmdb505";
    assert_eq!(read().await, before, "a page of TMDB is still to come");
    db.sql(
        "UPDATE sources SET state='missing',checked_at=now() WHERE key='9/1';
         UPDATE items SET changed_at='2020-01-01'",
    )
    .await;
    let all = "0/1 Der Film tvdb77, 0/2 TMDB Special tmdb503, 1/1 One tmdb500+tvdb71, \
               1/2 Two tmdb501, 1/3 Three tmdb502+tvdb75, 1/4 Vier tvdb73, 1/5 Fuenf tvdb74, \
               1/6 Eins (2) tvdb81, 1/8 TBA tvdb79, 3/1 Five tmdb504, 3/2 Six tmdb505, \
               - Short 1 anidb900";
    assert_eq!(read().await, all);
    let heard = "SELECT string_agg(i.title,', ' ORDER BY i.id) FROM items i
         WHERE i.id<6 AND i.changed_at>'2020-01-01'";
    assert_eq!(db.sql(heard).await, "A Show, Specials, Season 1");
    // The place is the same item, so what stands on it stays.
    let place = "SELECT i.id||' '||i.date FROM episodes e JOIN items i ON i.id=e.item_id
         WHERE e.season_id=2 AND e.number=1";
    assert_eq!(db.sql(place).await, "14 2020-12-01");
    let english = "SELECT string_agg(t.title,', ' ORDER BY t.title) FROM titles t
         JOIN episodes e ON e.item_id=t.item_id WHERE t.provider='tvdb' AND t.type='translation'";
    let names = db.sql(english).await;
    for name in ["Der Film (en)", "Fuenf (en)", "Vier (en)"] {
        assert!(names.contains(name), "{names}");
    }
    db.sql("UPDATE items SET changed_at='2020-01-01'").await;
    assert_eq!(read().await, all);
    let told = "SELECT count(*) FROM items WHERE changed_at>'2020-01-01'";
    assert_eq!(db.sql(told).await, "0", "the same answers again");

    // TMDB's own pages of 0/2 and 1/2 are asked which episodes they are.
    let asked = "SELECT string_agg(key,', ' ORDER BY key) FROM sources
         WHERE provider='tmdb' AND section='anime_episode' AND state='waiting'";
    assert_eq!(db.sql(asked).await, "9/0/2, 9/1/2");
    for (key, item, tvdb, name, date) in [
        ("9/0/2", 15, 83, "TMDB Special", "2020-02-20"),
        // Somebody entered the ID of another episode by hand.
        ("9/1/2", 11, 71, "Two", "2020-01-08"),
    ] {
        let body = json!({"id": 488 + item, "name": name, "air_date": date, "episode_number": 2,
            "season_number": i32::from(item == 11), "external_ids": {"tvdb_id": tvdb}});
        answer(&db, "tmdb", key, &body.to_string()).await;
        db.sql(&format!(
            "UPDATE sources SET item_id={item},section='anime_episode' WHERE key='{key}'"
        ))
        .await;
    }
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    let numbers = "SELECT string_agg(episode_id||' '||season||'/'||number,', ' ORDER BY episode_id)
         FROM episode_numbers WHERE provider='tvdb' AND episode_id IN (11,15)";
    assert_eq!(db.sql(numbers).await, "15 1/7");
    assert_eq!(db.sql(heard).await, "A Show");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_announced_episode_follows_tvdb_until_it_airs() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "ALTER TABLE items ALTER COLUMN id RESTART WITH 100;
         INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'show','A Show',NULL),(2,'season','Season 1',NULL),(3,'season','Specials',NULL),
           (10,'episode','One','2020-01-01'),(11,'episode','Old','2020-01-08');
         INSERT INTO shows(item_id,anime) VALUES(1,false);
         INSERT INTO seasons(item_id,show_id,number) VALUES(2,1,1),(3,1,0);
         INSERT INTO episodes(item_id,season_id,number) VALUES(10,2,1),(11,2,2);
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (1,'show','tvdb','7'),(2,'season','tmdb','52'),(3,'season','tmdb','53'),
            (10,'episode','tmdb','500'),(10,'episode','tvdb','71'),
           (11,'episode','tvdb','72')",
    )
    .await;
    let read = async |list: &[(i32, i32, i32, &str, &str)]| {
        let episodes: Vec<_> = list
            .iter()
            .map(|(id, season, number, date, name)| {
                json!({"id": id, "seriesId": 7, "seasonNumber": season, "number": number,
                    "aired": date, "name": name})
            })
            .collect();
        let body = json!({"data": {"id": 7, "name": "A Show", "episodes": episodes}});
        db.sql("DELETE FROM sources WHERE provider='tvdb'").await;
        answer(&db, "tvdb", "7", &body.to_string()).await;
        service.cli(&["reparse", "--provider", "tvdb"]).await;
        db.sql(
            "SELECT string_agg(s.number||'/'||e.number||' '||i.title||' '||i.date,', '
                   ORDER BY s.number,e.number)
             FROM items i JOIN episodes e ON e.item_id=i.id JOIN seasons s ON s.item_id=e.season_id",
        )
        .await
    };
    let one = (71, 1, 1, "2020-01-01", "One");
    let held = "1/1 One 2020-01-01, 1/2 Old 2020-01-08";
    let list = [
        one,
        (73, 1, 3, "2999-01-01", "Three"),
        (74, 0, 1, "2999-02-01", "Making of"),
    ];
    // TVDB has no 72 any more, but that one has long aired.
    let three = format!("{held}, 1/3 Three 2999-01-01");
    assert_eq!(read(&list).await, three);
    // Another day and name, and then another number.
    let list = [one, (73, 1, 3, "2999-01-08", "The Third")];
    let third = format!("{held}, 1/3 The Third 2999-01-08");
    assert_eq!(read(&list).await, third);
    let list = [one, (73, 1, 4, "2999-01-08", "The Third")];
    let fourth = format!("{held}, 1/4 The Third 2999-01-08");
    assert_eq!(read(&list).await, fourth);
    assert_eq!(read(&[one]).await, held, "taken back");

    // An episode list that was read after the series knows more than it.
    let list = json!({"data": {"id": 7, "name": "A Show", "episodes": [
        {"id": 73, "seriesId": 7, "seasonNumber": 1, "number": 3, "aired": "2999-01-15",
         "name": "Third at Last"}]}});
    answer(&db, "tvdb", "7/episodes/eng/0", &list.to_string()).await;
    db.sql(
        "UPDATE sources SET checked_at=now() WHERE key='7';
         UPDATE sources SET checked_at=now()+interval '1 minute' WHERE key='7/episodes/eng/0';
         UPDATE sources SET language_id=(SELECT id FROM terms WHERE code='eng' OR code='en' LIMIT 1)
         WHERE key='7/episodes/eng/0'",
    )
    .await;
    service.cli(&["reparse", "--provider", "tvdb"]).await;
    let found = db
        .sql("SELECT i.title||' '||i.date FROM items i JOIN episodes e ON e.item_id=i.id AND e.number=3")
        .await;
    assert_eq!(found, "Third at Last 2999-01-15");
}

/// AniDB's episode holds the place, and TMDB's stands beside the season. As one
/// they keep the place, its numbers and the UUID that the files are on.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_episode_without_a_place_takes_that_of_its_twin() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(1,'show','A Show'),
           (3,'season','Season 1'),(10,'episode','Eins'),(11,'episode','Zwei'),(20,'episode','One');
         INSERT INTO shows(item_id,anime) VALUES(1,true) ON CONFLICT DO NOTHING;
         INSERT INTO seasons(item_id,show_id,number) VALUES(3,1,1);
         INSERT INTO episodes(item_id,season_id,number) VALUES(10,3,1),(11,3,2);
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES
           (10,'episode','anidb','900'),(20,'episode','tmdb','500'),
           (20,'episode','tmdb_order','9/1/1');
         INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
           VALUES(10,'thexem','tvdb',1,'1')",
    )
    .await;
    let uuid = async |id: u32| {
        let uuid = db
            .sql(&format!("SELECT uuid FROM items WHERE id={id}"))
            .await;
        uuid.trim().to_owned()
    };
    let (placed, loose) = (uuid(10).await, uuid(20).await);
    service
        .cli(&["catalog", "correct", "merge", &placed, "--target", &loose])
        .await;
    let left = db
        .sql(
            "SELECT string_agg(e.item_id||':'||e.number||':'||coalesce(n.number,'-'),' '
                 ORDER BY e.number)
             FROM episodes e LEFT JOIN episode_numbers n ON n.episode_id=e.item_id",
        )
        .await;
    assert_eq!(left.trim(), "20:1:1 11:2:-");
    let ids =
        "SELECT string_agg(provider,' ' ORDER BY provider) FROM external_ids WHERE item_id=20";
    assert_eq!(db.sql(ids).await.trim(), "anidb tmdb tmdb_order");
    let merged =
        "SELECT count(*) FROM item_merges m JOIN items i ON i.uuid=m.new_uuid WHERE i.id=20";
    assert_eq!(db.sql(merged).await.trim(), "1");
}

/// A wrong match can mark a series as anime. Its own language tells, unless
/// AniDB or AniList has an entry for it.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_series_of_another_country_is_no_anime() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE
             VALUES(1,'show','A Show'),(2,'season','Season 1');
         INSERT INTO shows(item_id,anime) VALUES(1,true)
             ON CONFLICT(item_id) DO UPDATE SET anime=true;
         INSERT INTO seasons(item_id,show_id,number) VALUES(2,1,1);
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1,'show','tmdb','9')",
    )
    .await;
    let read = async |language: &str| {
        let show = json!({"id": 9, "name": "A Show", "original_language": language});
        answer(&db, "tmdb", "9", &show.to_string()).await;
        service.cli(&["reparse", "--provider", "tmdb"]).await;
        db.sql("SELECT anime FROM shows WHERE item_id=1").await
    };
    assert_eq!(read("ja").await, "t");
    assert_eq!(read("en").await, "f");
    db.sql("INSERT INTO external_ids(item_id,kind,provider,value) VALUES(2,'season','anidb','10')")
        .await;
    assert_eq!(read("en").await, "t");
}
