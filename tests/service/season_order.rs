//! The seasons that TheXEM makes of a show.

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::support::{Database, Postgres, Service};

type Seasons<'a> = &'a [(i32, i32)];

fn slots(seasons: Seasons) -> Vec<(i32, i32)> {
    seasons
        .iter()
        .flat_map(|&(season, count)| (1..=count).map(move |n| (season, n)))
        .collect()
}

/// Keep a map whose rows go through the seasons of all three side by side.
async fn map(
    db: &Database<'_>,
    show: i32,
    tvdb: Seasons<'_>,
    scene: Seasons<'_>,
    anidb: Seasons<'_>,
) {
    keep(db, show, &slots(tvdb), &slots(scene), &slots(anidb)).await;
}

/// Keep a map with these rows.
async fn keep(
    db: &Database<'_>,
    show: i32,
    tvdb: &[(i32, i32)],
    scene: &[(i32, i32)],
    anidb: &[(i32, i32)],
) {
    let rows: Vec<Value> = (0..tvdb.len())
        .map(|i| {
            let place = |of: &[(i32, i32)]| {
                json!({"season": of[i].0, "episode": of[i].1, "absolute": i + 1})
            };
            json!({"tvdb": place(tvdb), "scene": place(scene), "anidb": place(anidb)})
        })
        .collect();
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    let body = json!({"result": "success", "data": rows, "message": ""}).to_string();
    gzip.write_all(body.as_bytes()).unwrap();
    let body = hex::encode(gzip.finish().unwrap());
    db.sql(&format!(
        "DELETE FROM sources WHERE provider='thexem' AND item_id={show};
         WITH s AS (INSERT INTO sources(item_id,provider,section,key,state)
            VALUES({show},'thexem',CASE WHEN {show}=1 THEN 'anime' ELSE 'tv' END,'{show}','ready')
            RETURNING id)
         INSERT INTO answers(source_id,checksum,body)
         SELECT id,sha256('{body}'),decode('{body}','hex') FROM s"
    ))
    .await;
}

async fn show(db: &Database<'_>, id: i32, anime: bool, seasons: Seasons<'_>) {
    db.sql(&format!(
        "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE
             VALUES({id},'00000000-0000-4000-8000-00000000000{id}','show','Show {id}');
         INSERT INTO shows(item_id,anime) VALUES({id},{anime});
         INSERT INTO external_ids(item_id,kind,provider,value)
             VALUES({id},'show','tvdb','{id}'),({id},'show','tmdb','9{id}')"
    ))
    .await;
    for &(season, count) in seasons {
        let own = id * 1000 + season * 100;
        db.sql(&format!(
            "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE
                 VALUES({own},'season','Season {season}');
             INSERT INTO seasons(item_id,show_id,number) VALUES({own},{id},{season});
             INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE
                 SELECT {own}+n,'episode','{season}x'||n FROM generate_series(1,{count}) n;
             INSERT INTO episodes(item_id,season_id,number)
                 SELECT {own}+n,{own},n FROM generate_series(1,{count}) n"
        ))
        .await;
    }
}

/// Anime with one season is split as AniDB has it, another show with several
/// seasons as the scene has it, and a map that clashes changes nothing.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn thexem_orders_a_show_with_any_number_of_seasons() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "orders"]).await;
    show(&db, 1, true, &[(1, 23)]).await;
    show(&db, 2, false, &[(0, 1), (1, 3), (2, 4), (3, 2)]).await;
    db.sql("ALTER TABLE items ALTER COLUMN id RESTART WITH 9000")
        .await;
    map(&db, 1, &[(1, 23)], &[(1, 23)], &[(1, 11), (2, 12)]).await;
    // The map ends before season 3.
    let scene: Seasons = &[(1, 3), (2, 2), (3, 2)];
    map(&db, 2, &[(1, 3), (2, 4)], scene, &[(1, 7)]).await;
    service.cli(&["reparse", "--provider", "thexem"]).await;

    let running = service.start("serve").await;
    let api = running.api();
    let read = async |path: String| {
        let path = format!("/v1/catalog/{path}");
        api.authenticated(&token, &path, 200).await
    };
    let id = |show: i32| format!("00000000-0000-4000-8000-00000000000{show}");
    // The seasons of a show and the episodes in each.
    let seasons = async |show: i32| {
        let page = read(format!("{}/links?relation=season", id(show))).await;
        let mut found = Vec::new();
        for season in page["links"].as_array().unwrap() {
            let number = season["position"].as_i64().unwrap();
            let season_id = season["entity_id"].as_str().unwrap();
            let page = read(format!("{season_id}/links?relation=episode")).await;
            let titles: Vec<&str> = page["links"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["title"].as_str().unwrap())
                .collect();
            let (first, last) = (titles[0], titles[titles.len() - 1]);
            found.push(format!("{number}: {} {first}-{last}", titles.len()));
        }
        found.sort();
        found.join(", ")
    };
    assert_eq!(seasons(1).await, "1: 11 1x1-1x11, 2: 12 1x12-1x23");
    let record = read(id(1)).await;
    let ranges = record.to_string();
    assert!(ranges.contains("\"first_episode\":12"), "{ranges}");
    let found = read(format!("{}/links?order=thexem&season=2&number=1", id(1))).await;
    assert_eq!(found["links"][0]["title"], "1x12", "{found}");

    // A shift inside season 2 tells nothing of season 3, so that would clash
    // with it: the map is not used.
    assert_eq!(
        seasons(2).await,
        "0: 1 0x1-0x1, 1: 3 1x1-1x3, 2: 4 2x1-2x4, 3: 2 3x1-3x2"
    );

    // With the last season in it the map counts, and the first one stays.
    let scene: Seasons = &[(1, 3), (2, 2), (3, 2), (4, 2)];
    map(&db, 2, &[(1, 3), (2, 4), (3, 2)], scene, &[(1, 9)]).await;
    service.cli(&["reparse", "--provider", "thexem"]).await;
    let split = "0: 1 0x1-0x1, 1: 3 1x1-1x3, 2: 2 2x1-2x2, 3: 2 2x3-2x4, 4: 2 3x1-3x2";
    assert_eq!(seasons(2).await, split);
    let page = read(format!("{}/links?relation=season", id(2))).await;
    let own = page["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|season| season["position"] == 1)
        .unwrap();
    assert_eq!(own["source"], "thexem", "{own}");
    let page = read(format!("{}/links?relation=source_season", id(2))).await;
    assert_eq!(page["links"].as_array().unwrap().len(), 2, "{page}");

    // A map that only counts otherwise inside a season keeps the seasons, and
    // says that they are its own.
    show(&db, 3, false, &[(1, 3), (2, 2)]).await;
    let aired = slots(&[(1, 3), (2, 2)]);
    let mut scene = aired.clone();
    scene.swap(1, 2);
    keep(&db, 3, &aired, &scene, &aired).await;
    service.cli(&["reparse", "--provider", "thexem"]).await;
    let page = read(format!("{}/links?relation=season", id(3))).await;
    let own = page["links"].as_array().unwrap();
    assert_eq!(own.len(), 2, "{page}");
    assert!(own.iter().all(|s| s["source"] == "thexem"), "{page}");
    let page = read(format!("{}/links?relation=source_season", id(3))).await;
    assert!(page["links"].as_array().unwrap().is_empty(), "{page}");
    let found = read(format!("{}/links?order=thexem&season=1&number=2", id(3))).await;
    assert_eq!(found["links"][0]["title"], "1x3", "{found}");

    // The same answer again is no change.
    db.sql("UPDATE items SET changed_at='2020-01-01'").await;
    service.cli(&["reparse", "--provider", "thexem"]).await;
    let changed = "SELECT count(*)::text FROM items WHERE changed_at>'2020-01-01'";
    assert_eq!(db.sql(changed).await, "0");

    // A map that goes back to TVDB's order takes its own back.
    let same: Seasons = &[(1, 3), (2, 4), (3, 2)];
    map(&db, 2, same, same, same).await;
    service.cli(&["reparse", "--provider", "thexem"]).await;
    assert_eq!(
        seasons(2).await,
        "0: 1 0x1-0x1, 1: 3 1x1-1x3, 2: 4 2x1-2x4, 3: 2 3x1-3x2"
    );
}
