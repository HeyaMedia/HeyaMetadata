//! Numbers that episodes, seasons and shows lack are found in the answers that
//! are kept, first as a dry run, and can be put back.

use serde_json::{Value, json};

use super::anime_entries::answer;
use super::support::{Database, Postgres, Service};

/// Every row that a mend can touch, but not when it changed.
const STORED: &str = "SELECT md5(string_agg(r,' ' ORDER BY r)) FROM (
    SELECT 'i'||(to_jsonb(t)-'changed_at')::text AS r FROM items t
    UNION ALL SELECT 'w'||to_jsonb(t)::text FROM shows t
    UNION ALL SELECT 's'||to_jsonb(t)::text FROM seasons t
    UNION ALL SELECT 'e'||to_jsonb(t)::text FROM episodes t
    UNION ALL SELECT 'x'||to_jsonb(t)::text FROM external_ids t
    UNION ALL SELECT 'n'||to_jsonb(t)::text FROM episode_numbers t
    UNION ALL SELECT 't'||to_jsonb(t)::text FROM titles t
    UNION ALL SELECT 'r'||to_jsonb(t)::text FROM relations t
    UNION ALL SELECT 'm'||to_jsonb(t)::text FROM item_merges t) s";

/// A dry run writes nothing, the change can be put back, and a second time
/// nothing is left to do. Returns what the dry run said.
async fn there_and_back(service: &Service, db: &Database<'_>, part: &str, after: &str) -> String {
    let before = db.sql(STORED).await;
    let said = service.cli(&["mend", part]).await;
    assert!(said.contains("Nothing was written."), "{said}");
    assert_eq!(db.sql(STORED).await, before, "{said}");
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("before");
    let file = file.to_str().unwrap();
    service.cli(&["mend", part, "--apply", file]).await;
    let stands = db.sql(after).await;
    let changed = db.sql(STORED).await;
    assert_ne!(changed, before, "{said}");
    service.cli(&["mend", "--back", file]).await;
    assert_eq!(db.sql(STORED).await, before, "put back");
    let again = directory.path().join("again");
    let again = again.to_str().unwrap();
    service.cli(&["mend", part, "--apply", again]).await;
    assert_eq!(db.sql(after).await, stands);
    format!("{said}\n{stands}")
}

/// A show with two seasons of four weekly episodes each.
async fn show(db: &Database<'_>) {
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE
             VALUES(1,'show','Long Show'),(11,'season','Season 1'),(12,'season','Season 2');
         INSERT INTO shows(item_id,anime) VALUES(1,true);
         INSERT INTO seasons(item_id,show_id,number) VALUES(11,1,1),(12,1,2);
         INSERT INTO items(id,kind,title,date) OVERRIDING SYSTEM VALUE
             SELECT 100+n,'episode','Episode '||n,(date '2020-01-01'+7*n)::text
             FROM generate_series(1,8) n;
         INSERT INTO episodes(item_id,season_id,number)
             SELECT 100+n,CASE WHEN n<5 THEN 11 ELSE 12 END,CASE WHEN n<5 THEN n ELSE n-4 END
             FROM generate_series(1,8) n;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT 100+n,'episode','tmdb',900+n FROM generate_series(1,8) n;
         INSERT INTO external_ids(item_id,kind,provider,value)
             VALUES(1,'show','tvdb','7'),(1,'show','tmdb','9');
         ALTER TABLE items ALTER COLUMN id RESTART WITH 9000",
    )
    .await;
}

async fn lists(db: &Database<'_>, rows: Value) {
    answer(db, "anime_lists", "7", &rows.to_string()).await;
}

/// The answer of AniDB for an entry, whose episode `n` was shown in week
/// `first+n`.
async fn entry(db: &Database<'_>, entry: u32, first: i64, count: i64) {
    let mut episodes = String::new();
    for n in 1..=count {
        let day = db
            .sql(&format!("SELECT date '2020-01-01'+7*{}", first + n))
            .await;
        episodes += &format!(
            "<episode id=\"{}\"><epno type=\"1\">{n}</epno><airdate>{day}</airdate>\
             <title xml:lang=\"en\">Part {n}</title></episode>",
            entry * 100 + n as u32
        );
    }
    let body = format!(
        "<anime id=\"{entry}\"><type>TV Series</type><titles>\
         <title xml:lang=\"en\" type=\"main\">Entry {entry}</title></titles>\
         <episodes>{episodes}</episodes></anime>"
    );
    answer(db, "anidb", &format!("7/{entry}/{entry}"), &body).await;
}

const NUMBERS: &str = "SELECT string_agg(x.item_id||':'||x.value,' ' ORDER BY x.item_id)
    FROM external_ids x WHERE x.provider='anidb'";

/// AniDB counts a long series as one entry. Its number belongs to the show, and
/// the item that the list of titles made for it leads there.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_of_every_season_is_the_show() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    db.sql(
        "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE
             VALUES(50,'00000000-0000-4000-8000-000000000050','show','Nagai Show'),
                   (60,'00000000-0000-4000-8000-000000000060','show','Another');
         INSERT INTO shows(item_id,anime) VALUES(50,true),(60,true);
         INSERT INTO external_ids(item_id,kind,provider,value)
             VALUES(50,'show','anidb','900'),(60,'show','tmdb','61');
         INSERT INTO titles(item_id,provider,type,title) VALUES(50,'anidb','main','Nagai Show');
         INSERT INTO relations(item_id,other_id,provider,type) VALUES(60,50,'anidb','related:Sequel')",
    )
    .await;
    lists(&db, json!([{"anidb_id":900,"tvdb_id":7,"type":"TV"}])).await;
    entry(&db, 900, 0, 8).await;
    let after = format!(
        "{NUMBERS} UNION ALL SELECT 'leads to '||(SELECT id FROM items
        WHERE uuid=new_uuid) FROM item_merges"
    );
    let said = there_and_back(&service, &db, "seasons", &after).await;
    let episodes = (1..=8).map(|n| format!("{}:{}", 100 + n, 90_000 + n));
    let all = format!("1:900 {}", episodes.collect::<Vec<_>>().join(" "));
    assert!(said.contains(&all), "{said}");
    assert!(said.contains("leads to 1"), "{said}");
    assert!(said.contains("2 before, 0 after"), "{said}");
}

/// Two entries share the second season: neither is that season, but each knows
/// its episodes by their days.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_part_of_a_season_has_the_numbers_of_its_episodes() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    lists(
        &db,
        json!([
            {"anidb_id":901,"tvdb_id":7,"type":"TV","season":{"tvdb":1}},
            {"anidb_id":902,"tvdb_id":7,"type":"TV","season":{"tvdb":2}},
            {"anidb_id":903,"tvdb_id":7,"type":"TV","season":{"tvdb":2},"episode_offset":{"tvdb":2}},
            {"anidb_id":904,"tvdb_id":7,"type":"MOVIE","season":{"tvdb":0}}
        ]),
    )
    .await;
    entry(&db, 901, 0, 4).await;
    entry(&db, 902, 4, 2).await;
    entry(&db, 903, 6, 2).await;
    // Once placed by its number, though its entry begins later.
    db.sql(
        "INSERT INTO external_ids(item_id,kind,provider,value)
             VALUES(101,'episode','anidb','90201')",
    )
    .await;
    // The parts of a film that came out beside the series.
    entry(&db, 904, 0, 4).await;
    let said = there_and_back(&service, &db, "seasons", NUMBERS).await;
    let all = "11:901 101:90101 102:90102 103:90103 104:90104 \
               105:90201 106:90202 107:90301 108:90302";
    assert!(said.contains(all), "{said}");
    // Reading the answers again does not place the film by its numbers.
    service.cli(&["reparse", "--provider", "anidb"]).await;
    let episodes = NUMBERS.to_owned() + " AND x.kind='episode'";
    assert_eq!(format!("11:901 {}", db.sql(&episodes).await), all);
}

/// A season that TheXEM makes of a show with one has the AniDB number, and not
/// TVDB's empty season of the same number.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_mapped_season_takes_the_number_from_its_empty_twin() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    db.sql(
        "UPDATE episodes SET season_id=11,number=item_id-100;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(12,'season','anidb','902')",
    )
    .await;
    let rows: Vec<Value> = (1..=8)
        .map(|n| {
            let place = if n < 5 { (1, n) } else { (2, n - 4) };
            let place = json!({"season": place.0, "episode": place.1, "absolute": n});
            json!({"tvdb": place, "scene": place, "anidb": place})
        })
        .collect();
    let map = json!({"result":"success","data":rows,"message":""});
    answer(&db, "thexem", "7", &map.to_string()).await;
    lists(
        &db,
        json!([
            {"anidb_id":901,"tvdb_id":7,"type":"TV","season":{"tvdb":1}},
            {"anidb_id":902,"tvdb_id":7,"type":"TV","season":{"tvdb":2}}
        ]),
    )
    .await;
    let held = "SELECT string_agg(s.number||':'||x.value,' ' ORDER BY x.value) FROM seasons s
        JOIN external_ids x ON x.item_id=s.item_id AND x.provider='anidb'";
    let said = there_and_back(&service, &db, "seasons", held).await;
    assert!(said.contains("-2:902"), "{said}");

    // What changed since stays when the former rows are put back.
    db.sql("UPDATE external_ids SET item_id=12 WHERE provider='anidb' AND value='902'")
        .await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("before");
    let file = file.to_str().unwrap();
    service.cli(&["mend", "seasons", "--apply", file]).await;
    db.sql("UPDATE external_ids SET item_id=11 WHERE provider='anidb' AND value='902'")
        .await;
    let said = service.cli(&["mend", "--back", file]).await;
    assert!(said.contains("1 rows changed since and stay"), "{said}");
    assert!(db.sql(held).await.contains("1:902"));
}

/// An entry without a season at TVDB runs through several of them. Ours is that
/// entry only when it does too, whatever its number.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_of_several_tvdb_seasons_needs_such_a_season() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    lists(
        &db,
        json!([
            {"anidb_id":901,"tvdb_id":7,"type":"TV","season":{"tmdb":1}},
            {"anidb_id":902,"tvdb_id":7,"type":"TV","season":{"tmdb":2,"tvdb":3}}
        ]),
    )
    .await;
    let tvdb = |split: u32| {
        format!(
            "DELETE FROM episode_numbers;
             INSERT INTO episode_numbers(episode_id,provider,ordering,season,number)
                 SELECT 100+n,'tvdb','tvdb',CASE WHEN n<{split} THEN 1 ELSE 2 END,n::text
                 FROM generate_series(1,4) n"
        )
    };
    let directory = tempfile::tempdir().unwrap();
    for (split, stands) in [(5, "0"), (3, "1")] {
        db.sql(&tvdb(split)).await;
        let file = directory.path().join(split.to_string());
        let file = file.to_str().unwrap();
        service.cli(&["mend", "seasons", "--apply", file]).await;
        let held = "SELECT count(*) FROM external_ids WHERE item_id=11 AND value='901'
            AND provider='anidb'";
        assert_eq!(db.sql(held).await, stands, "split at {split}");
    }
}

/// TVDB has the names in Japanese only. The days say which episode is which.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn days_give_episodes_their_tvdb_numbers() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    let names = ["朝", "昼", "夜", "春", "夏", "秋", "冬", "雪"];
    let mut episodes = Vec::new();
    for (n, name) in (1..).zip(names) {
        let day = db.sql(&format!("SELECT date '2020-01-01'+7*{n}")).await;
        let place = if n < 5 { (1, n) } else { (2, n - 4) };
        episodes.push(json!({"id": 70 + n, "seriesId": 7, "seasonNumber": place.0,
            "number": place.1, "aired": day, "name": name}));
    }
    let show = json!({"data": {"id": 7, "name": "Long Show", "episodes": episodes}});
    answer(&db, "tvdb", "7", &show.to_string()).await;
    let held = "SELECT string_agg(x.item_id||':'||x.value,' ' ORDER BY x.item_id)
        FROM external_ids x WHERE x.kind='episode' AND x.provider='tvdb'";
    let said = there_and_back(&service, &db, "episodes", held).await;
    let all: Vec<String> = (1..=8).map(|n| format!("{}:{}", 100 + n, 70 + n)).collect();
    assert!(said.contains(&all.join(" ")), "{said}");
    assert!(said.contains("8 before, 0 after"), "{said}");
}

/// What TMDB says of a show in a list decides whether it is an anime. An entry
/// of AniDB and a show with an answer of its own keep their mark.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_list_says_which_of_its_shows_are_anime() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    show(&db).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE SELECT 20+n,'show','Liked '||n
             FROM generate_series(1,5) n;
         INSERT INTO shows(item_id,anime) VALUES(21,true),(22,false),(23,true),(24,true),(25,true);
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT 20+n,'show','tmdb',20+n FROM generate_series(1,5) n;
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(23,'show','anidb','23');
         INSERT INTO sources(item_id,provider,section,key,state) VALUES(24,'tmdb','tv','24','ready')",
    )
    .await;
    let liked = |id: u32, language: &str, genre: u32| {
        json!({"id": id, "name": format!("Liked {id}"), "original_language": language,
            "genre_ids": [genre], "first_air_date": "2020-01-01"})
    };
    let liked = [
        liked(21, "en", 35),
        liked(22, "ja", 16),
        liked(23, "en", 16),
        liked(24, "en", 35),
        // Made in Japan, and no animation.
        liked(25, "ja", 18),
    ];
    let show = json!({"id": 9, "name": "Long Show", "original_language": "ja",
        "recommendations": {"results": liked}});
    answer(&db, "tmdb", "9", &show.to_string()).await;
    let marked = "SELECT string_agg(item_id::text,' ' ORDER BY item_id) FROM shows WHERE anime";
    let said = there_and_back(&service, &db, "marks", marked).await;
    assert!(said.ends_with("1 22 23 24"), "{said}");
    assert!(
        said.contains("2 of them lose the mark, 1 others get it"),
        "{said}"
    );
    // Reading the answer again says the same.
    db.sql("UPDATE shows SET anime=NOT anime WHERE item_id IN (21,22,25)")
        .await;
    service.cli(&["reparse", "--provider", "tmdb"]).await;
    assert_eq!(db.sql(marked).await, "1 22 23 24");
}

/// MusicBrainz has a name in Latin letters often only to sort by. A person's is
/// turned round, and one that a better source says is left alone.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_name_to_sort_by_gives_an_artist_a_latin_name() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title,sort_title) OVERRIDING SYSTEM VALUE VALUES
             (1,'artist','山田花子','Yamada, Hanako'),(2,'artist','北風楽団','Kitakaze, Gakudan'),
             (3,'artist','夜明け','Yoake'),(4,'artist','朝日','Asahi');
         INSERT INTO terms(family,code,name) VALUES('type','person','Person');
         INSERT INTO artists(item_id,type_id)
             SELECT n,CASE WHEN n=1 THEN (SELECT min(id) FROM terms WHERE name='Person') END
             FROM generate_series(1,4) n;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT generate_series(1,4),1;
         INSERT INTO titles(item_id,provider,type,title)
             VALUES(4,'musicbrainz','alias','Morning Sun');
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT n,'musicbrainz','artist',n::text,'ready' FROM generate_series(1,4) n",
    )
    .await;
    let said = service.cli(&["mend", "names"]).await;
    assert!(said.contains("2 get their only Latin name"), "{said}");
    assert!(said.contains("山田花子: Hanako Yamada;"), "{said}");
    assert!(said.contains("夜明け: Yoake;"), "{said}");
}
