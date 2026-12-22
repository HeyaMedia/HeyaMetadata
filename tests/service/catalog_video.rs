use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::{Check, Movies, Postgres, Service, rows, text};

const SHOW: &str = "/3/tv/1200";
const SPECIALS: &str = "/3/tv/1200/season/0";
const SPECIAL: &str = "/3/tv/1200/season/0/episode/1";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn episodic_details_anime_numbering_and_imports() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "video-tests"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let check = Check {
        service: &service,
        api: running.api(),
        token,
        stub: &stub,
        db: &db,
    };
    let movie = super::movies(&check).await;
    let anime = episodic(&check).await;
    namesakes(&check).await;
    anime_orders(&check, &anime).await;
    franchise(&check, &anime).await;
    reviewed_orders(&check).await;
    super::audio::music_routes(check.stub);
    check
        .fetch("artist", json!({"musicbrainz":super::audio::mbid(1)}))
        .await;
    super::reviewed(&check, &movie).await;
    split_anime(&check).await;
    worker.stop().await;
    running.stop().await;
}

async fn reviewed_orders(check: &Check<'_>) {
    let show_path = "/3/tv/62856";
    check.stub.document(
        show_path,
        json!({
            "id":62856,"name":"The Real O'Neals","first_air_date":"2016-03-02",
            "number_of_episodes":29,"number_of_seasons":3,"episode_run_time":[23],
            "external_ids":{"tvdb_id":295519,"imdb_id":"tt4422756"}
        }),
    );
    let show = check.fetch("tv", json!({"tmdb":"62856"})).await;
    let path = format!("/v1/catalog/{show}");
    let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oneals.json");
    let import = ["catalog", "import", &show, "orders", seed.to_str().unwrap()];
    check.service.cli(&import).await;
    let placement = format!("{path}/links?relation=placement");
    let page = check.get(&placement).await;
    let links = rows(&page["links"]);
    assert_eq!(links.len(), 3);
    let placements: Vec<_> = links
        .iter()
        .flat_map(|row| rows(&row["placements"]))
        .collect();
    assert_eq!(placements.len(), 19);
    assert_eq!(
        placements
            .iter()
            .map(|row| text(&row["scheme"]))
            .collect::<BTreeSet<_>>()
            .len(),
        7
    );
    let absolute = check
        .get(&format!("{path}/links?order=tvdb.absolute&number=8"))
        .await;
    let aired = check
        .get(&format!("{path}/links?order=tmdb.aired&season=1&number=8"))
        .await;
    assert_eq!(absolute, aired);
    assert_eq!(rows(&absolute["links"]).len(), 1);
    assert_eq!(
        aired,
        check
            .service
            .json(&[
                "catalog",
                "links",
                &show,
                "--order",
                "tmdb.aired",
                "--season",
                "1",
                "--number",
                "8",
            ])
            .await
    );
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/oneals.json")).unwrap();
    let imported = rows(&fixture["episodes"])
        .iter()
        .find(|row| row["ids"]["tmdb"] == "1177520")
        .unwrap();
    check.stub.document(
        "/3/tv/62856/season/1/episode/8",
        json!({
            "id":1177520,"show_id":62856,"season_number":1,"episode_number":8,
            "name":imported["title"],"air_date":imported["date"],"external_ids":{"tvdb_id":5450807}
        }),
    );
    let episode = check
        .fetch("episode", json!({"tmdb_order":"62856/1/8"}))
        .await;
    assert_eq!(episode, absolute["links"][0]["entity_id"]);
    assert_eq!(
        check.get(&format!("/v1/catalog/{episode}")).await["record"]["title"],
        "The Real Book Club"
    );
    check.service.cli(&import).await;
    assert_eq!(check.get(&placement).await, page);

    let tvdb: Vec<_> = (1..=2).map(|n| json!({"id":1010+n,"seasonNumber":1,"number":n,"aired":"2016-03-02","absoluteNumber":n})).collect();
    check.stub.document("/v4/series/295519/extended", json!({"data":{
        "id":295519,"name":"The Real O'Neals","remoteIds":[{"id":"62856","sourceName":"TheMovieDB.com"}],"episodes":tvdb
    }}));
    check
        .ensure(&format!("{path}/ensure?section=tvdb"), "ready")
        .await;
    let day = check
        .get(&format!("{path}/links?order=tvdb&season=1"))
        .await;
    assert_eq!(
        rows(&day["links"])
            .iter()
            .filter(|row| row["date"] == "2016-03-02")
            .map(|row| text(&row["entity_id"]))
            .collect::<BTreeSet<_>>()
            .len(),
        2
    );
    let parts: Vec<_> = (1..=2)
        .map(|n| json!({"episode_number":n,"season_number":1,"name":format!("Part {n}")}))
        .collect();
    check.stub.document(
        "/3/tv/62856/season/1",
        json!({"id":77777,"name":"Season 1","season_number":1,"episodes":parts}),
    );
    let season = check.fetch("season", json!({"tmdb_order":"62856/1"})).await;
    let season_links = check
        .get(&format!("/v1/catalog/{season}/links?relation=episode"))
        .await;
    for (index, link) in rows(&season_links["links"]).iter().enumerate() {
        let n = index + 1;
        let tvdb_id = 1010 + n;
        check.stub.document(&format!("/3/tv/62856/season/1/episode/{n}"), json!({
            "id":88000+n,"name":format!("Part {n}"),"season_number":1,"episode_number":n,"external_ids":{"tvdb_id":tvdb_id}
        }));
        let anchor = text(&link["entity_id"]);
        let claim = format!(
            "SELECT entity_id FROM claim WHERE kind='episode' AND scheme='tvdb' AND value='{tvdb_id}'"
        );
        let other = check.db.sql(&claim).await;
        assert!(!other.is_empty());
        assert_ne!(other, anchor);
        let ids = json!({"tmdb_order":format!("62856/1/{n}")});
        if n == 1 {
            assert_eq!(check.fetch("episode", ids).await, anchor);
            assert_eq!(
                check
                    .db
                    .sql(&format!("SELECT redirect FROM entity WHERE id='{other}'"))
                    .await,
                anchor
            );
            let merged = check.get(&format!("{path}/links?order=tvdb")).await;
            assert!(
                rows(&merged["links"])
                    .iter()
                    .any(|row| row["entity_id"] == anchor)
            );
        } else {
            check
                .service
                .cli(&[
                    "catalog", "correct", "reject", &other, "--target", anchor, "--actor",
                    "fixture", "--reason", "disputed",
                ])
                .await;
            let pending = check
                .post("/v1/discoveries", &json!({"kind":"episode","ids":ids}), 202)
                .await;
            check.wait(&pending, "failed").await;
            assert_eq!(check.db.sql(&claim).await, other);
        }
    }
}

async fn split_anime(check: &Check<'_>) {
    let before = check.stub.count("/map/all");
    check.stub.document("/3/tv/8013", json!({
        "id":8013,"name":"Two parts","number_of_seasons":1,"number_of_episodes":13,
        "external_ids":{"tvdb_id":8014},"seasons":[{"season_number":0,"name":"Specials"},{"season_number":1,"name":"Season 1"}]
    }));
    let episodes: Vec<_> = (1..=13)
        .map(|n| json!({"episode_number":n,"season_number":1,"name":format!("Part {n:02}")}))
        .collect();
    check.stub.document("/3/tv/8013/season/1", json!({
        "id":8015,"name":"Season 1","season_number":1,"episodes":episodes,
        "watch/providers":{"results":{"US":{"link":"https://www.themoviedb.org/tv/8013/watch?locale=US","flatrate":[{"provider_id":8,"provider_name":"Native season service"}]}}}
    }));
    check.stub.document(
        "/3/tv/8013/season/1/episode/3",
        json!({"id":8016,"name":"Part 03","episode_number":3,"season_number":1}),
    );
    let map: Vec<_> = (1..=14).rev().map(|n| {
        let (season, number) = if n <= 2 { (1, n) } else { (2, n - 2) };
        json!({"tvdb":{"season":1,"episode":n,"absolute":n},"anidb":{"season":season,"episode":number,"absolute":number}})
    }).collect();
    check
        .stub
        .document("/map/all", json!({"result":"success","data":map}));
    let anime = check.fetch("anime", json!({"tmdb":"8013"})).await;
    let season = check
        .fetch("anime_season", json!({"tmdb_order":"8013/1"}))
        .await;
    let episode = check
        .fetch("anime_episode", json!({"tmdb_order":"8013/1/3"}))
        .await;
    let path = format!("/v1/catalog/{anime}");
    let calls = check.stub.count("/3/tv/8013/season/1");
    check
        .ensure(&format!("{path}/ensure?section=numbering"), "ready")
        .await;
    let record = check.get(&path).await;
    let data = &record["record"]["detail"]["data"];
    assert_eq!(data["seasons"], 2);
    assert_eq!(data["episodes"], 13);
    let order = rows(&data["season_order"]);
    assert_eq!(
        order
            .iter()
            .map(|row| (
                row["first_episode"].as_i64().unwrap(),
                row["last_episode"].as_i64().unwrap()
            ))
            .collect::<Vec<_>>(),
        [(1, 2), (3, 13)]
    );
    let first = text(&order[0]["entity_id"]);
    let second = text(&order[1]["entity_id"]);
    assert_eq!(BTreeSet::from([season.as_str(), first, second]).len(), 3);
    let split = format!("/v1/catalog/{second}");
    let overview = check.get(&split).await;
    assert_eq!(overview["record"]["ids"], json!({"thexem_order":"8013/2"}));
    let sources = check.get(&format!("{split}/sources")).await;
    assert_eq!(
        rows(&sources["sources"])
            .iter()
            .map(|s| text(&s["provider"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["tmdb", "thexem"])
    );
    assert_eq!(
        check.get(&format!("{split}/links?relation=episode")).await["links"][0]["entity_id"],
        episode
    );
    assert_eq!(
        check
            .get(&format!("{path}/links?relation=source_season"))
            .await["links"][0]["entity_id"],
        season
    );
    assert_eq!(
        check
            .post(
                "/v1/discoveries",
                &json!({"kind":"anime_season","ids":{"thexem_order":"8013/2"}}),
                200
            )
            .await["entity_id"],
        second
    );
    let expanded = format!("{path}/links?order=thexem&season=2");
    let page = check.get(&expanded).await;
    let links = rows(&page["links"]);
    assert_eq!(
        links
            .iter()
            .map(|link| link["position"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        (3..=13).collect::<Vec<_>>()
    );
    assert_eq!(links[0]["entity_id"], episode);
    assert_eq!(links[0]["target"]["value"], "8013/1/3");
    for id in [&anime, &season, second] {
        check.service.cli(&["catalog", "rebuild", id]).await;
    }
    assert_eq!(check.get(&split).await["revision"], overview["revision"]);
    assert_eq!(check.get(&expanded).await, page);

    let split_link = format!("href=\"/catalog/{second}\"");
    let overview = public_detail(check, &anime).await;
    for expected in [split_link.as_str(), "Specials", "Season 2", "TheXEM"] {
        assert!(overview.contains(expected), "{expected}");
    }
    let split = public_detail(check, second).await;
    let thexem = public_detail(check, &format!("{season}?order=thexem&season=2")).await;
    for body in [&split, &thexem] {
        assert!(!body.contains("Part 02"));
        assert!(body.contains("Part 03"));
    }
    assert!(thexem.contains("11 episodes"));
    assert!(
        public_detail(check, &format!("{season}?order=tmdb"))
            .await
            .contains("Part 02")
    );
    let current = public_detail(check, &episode).await;
    assert!(split.contains("Native season service"));
    for expected in [
        "Native season service",
        &split_link,
        "Season 2 · Episode 1",
        "aria-label=\"Next: Part 04\"",
        "Episode 1 of 11",
    ] {
        assert!(current.contains(expected), "{expected}");
    }
    assert!(!current.contains("aria-label=\"Previous: Part 02\""));
    let preview = public_detail(
        check,
        &format!("{}?from={season}", text(&links[1]["entity_id"])),
    )
    .await;
    for expected in ["Part 04", "E02", "order=thexem&amp;season=2"] {
        assert!(preview.contains(expected), "{expected}");
    }
    assert_eq!(check.stub.count("/map/all"), before + 1);
    assert_eq!(check.stub.count("/3/tv/8013/season/1"), calls);
}

async fn public_detail(check: &Check<'_>, id: &str) -> String {
    check
        .api
        .get(&format!("/catalog/{id}"), 200)
        .await
        .text()
        .to_owned()
}

pub(super) async fn episodic(check: &Check<'_>) -> String {
    let mut data: Value =
        serde_json::from_str(include_str!("../fixtures/series-1200.synthetic.json")).unwrap();
    data["videos"] = json!({"results":[{"site":"YouTube","key":"synthetic01","type":"Trailer"}]});
    data["images"]["logos"] = json!([{"file_path":"/show-logo.png","iso_639_1":"en"}]);
    check.stub.json_route(SHOW, move |url| {
        let mut data = data.clone();
        if url
            .query_pairs()
            .any(|(name, value)| name == "language" && value == "da-DK")
        {
            data["name"] = json!("Eksempelekspedition");
            data["overview"] = json!("En fiktiv ekspedition.");
        }
        data
    });
    let mut season: Value =
        serde_json::from_str(include_str!("../fixtures/season-12000.synthetic.json")).unwrap();
    season["poster_path"] = json!("/season.jpg");
    check.stub.document(SPECIALS, season);
    let mut episode: Value =
        serde_json::from_str(include_str!("../fixtures/episode-120001.synthetic.json")).unwrap();
    episode["still_path"] = json!("/still.jpg");
    check.stub.document(SPECIAL, episode);
    let show = check.fetch("tv", json!({"tmdb":"1200"})).await;
    let path = format!("/v1/catalog/{show}");
    let record = check.get(&path).await["record"].take();
    assert_eq!(record["ids"]["tvdb"], "9007199254740993");
    assert_eq!(record["detail"]["data"]["episodes"], 0);
    assert_eq!(record["date"], "2020-03");
    assert_eq!(record["detail"]["data"]["certifications"]["US"], "TV-PG");
    assert_eq!(record["counts"]["cast"], 2);
    for key in ["crew", "video", "network", "studio", "creator"] {
        assert_eq!(record["counts"][key], 1);
    }
    assert!(record["counts"]["recommendation"].as_u64().unwrap() >= 1);
    assert!(!rows(&record["artwork"]).is_empty());
    assert!(rows(&record["genres"]).contains(&json!("Animation")));
    assert_eq!(record["detail"]["data"]["status"], "Returning Series");
    assert_eq!(
        record["detail"]["data"]["homepage"],
        "https://example.invalid/expedition"
    );
    assert!(rows(&record["aliases"]).contains(&json!("Eksempelekspedition")));
    assert_eq!(
        check.get(&format!("{path}/links?relation=crew")).await["links"][0]["role"],
        "Writer"
    );
    check
        .ensure(&format!("{path}/ensure?language=da-DK"), "ready")
        .await;
    let da = check.get(&format!("{path}?language=da-DK")).await["record"].take();
    assert_eq!(da["title"], "Eksempelekspedition");
    assert_eq!(da["overview"], "En fiktiv ekspedition.");
    assert_eq!(check.stub.count(SPECIALS), 0);
    let specials = check.fetch("season", json!({"tmdb_order":"1200/0"})).await;
    assert_eq!(
        check.get(&format!("{path}/links?relation=season")).await["links"][0]["entity_id"],
        specials
    );
    let season = check.get(&format!("/v1/catalog/{specials}")).await["record"].take();
    assert_eq!(season["date"], "2020");
    assert_eq!(season["detail"]["data"]["episode_count"], 1);
    assert_eq!(season["artwork"][0]["path"], "/season.jpg");
    assert_eq!(check.stub.count(SPECIAL), 0);
    let episode = check
        .fetch("episode", json!({"tmdb_order":"1200/0/1"}))
        .await;
    assert_eq!(
        check
            .get(&format!("/v1/catalog/{specials}/links?relation=episode"))
            .await["links"][0]["entity_id"],
        episode
    );
    let episode = check.get(&format!("/v1/catalog/{episode}")).await["record"].take();
    assert_eq!(episode["artwork"][0]["path"], "/still.jpg");
    assert!(text(&episode["overview"]).starts_with("An independently"));
    assert_eq!(episode["date"], "2020-03");
    assert_eq!(episode["detail"]["data"]["season"], 0);
    assert_eq!(episode["detail"]["data"]["runtime"], 0);
    assert_eq!(episode["ratings"][0]["value"].as_f64(), Some(0.0));
    assert_eq!(episode["counts"]["guest_stars"], 1);
    check
        .post(
            "/v1/discoveries",
            &json!({"kind":"episode","ids":{"tmdb_order":"1200/0/0"}}),
            400,
        )
        .await;
    check.stub.document("/shows/17",json!({"id":17,"name":"Expedition","externals":{"imdb":"tt9991200"},"rating":{"average":7.5},"_embedded":{"cast":[{"person":{"name":"Actor","id":76}}]}}));
    assert_eq!(check.fetch("tv", json!({"tvmaze":"17"})).await, show);
    assert_eq!(rows(&check.get(&path).await["record"]["ratings"]).len(), 2);
    let sources = check.get(&format!("{path}/sources")).await;
    assert_eq!(
        rows(&sources["sources"])
            .iter()
            .map(|record| text(&record["observed_title"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["Example Expedition", "Expedition"])
    );
    assert_eq!(check.stub.count(SHOW), 2);
    let anime = check.fetch("anime", json!({"tmdb":"1200"})).await;
    assert_ne!(anime, show);
    assert_eq!(
        check.get(&format!("/v1/catalog/{anime}")).await["record"]["detail"]["kind"],
        "anime"
    );
    anime
}

async fn namesakes(check: &Check<'_>) {
    for ([first, second], title) in [
        ([1978, 2004], "Battlestar Galactica"),
        ([1963, 2005], "Doctor Who"),
    ] {
        for year in [first, second] {
            check.stub.document(&format!("/3/tv/{year}"),json!({"id":year,"name":title,"first_air_date":year.to_string(),"credits":{"cast":[{"id":year+50000,"name":format!("Lead {year}")}]}}));
            check.fetch("tv", json!({"tmdb":year.to_string()})).await;
        }
        let route = "/v1/discoveries";
        let mut query = json!({"kind":"tv","query":title});
        assert_eq!(
            rows(&check.post(route, &query, 200).await["candidates"]).len(),
            2
        );
        query["year"] = json!(second);
        let year = check.post(route, &query, 200).await;
        assert_eq!(year["candidates"][0]["date"], second.to_string());
        let ranked = check
            .post(
                route,
                &json!({"kind":"tv","query":title,"hints":{"cast":format!("Lead {second}")}}),
                200,
            )
            .await;
        assert_eq!(ranked["state"], "needs_selection");
        assert_eq!(ranked["candidates"][0]["date"], second.to_string());
    }
}

pub(super) async fn anime_orders(check: &Check<'_>, anime: &str) {
    let path = format!("/v1/catalog/{anime}");
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cours.json");
    let import = ["catalog", "import", anime, "anime_lists", fixture];
    check.service.cli(&import).await;
    let route = format!("{path}/links?relation=cour");
    let page = check.get(&route).await;
    assert_eq!(rows(&page["links"]).len(), 2);
    assert_eq!(page["links"][1]["external_ids"]["anilist"], "12001");
    assert!(
        check.get(&path).await["record"]["ids"]
            .get("anidb")
            .is_none()
    );
    check.stub.document(
        "/map/all",
        json!({"result":"success","data":[
            {"anidb":{"season":1,"episode":11,"absolute":11},"tvdb":{"season":1,"episode":11}},
            {"anidb":{"season":2,"episode":1,"absolute":12},"tvdb":{"season":1,"episode":12}},
            {"anidb":{"season":2,"episode":2,"absolute":13},"tvdb":{"season":1,"episode":13}}
        ]}),
    );
    check
        .ensure(&format!("{path}/ensure?section=numbering"), "ready")
        .await;
    let update = check.get(&route).await;
    assert_eq!(update["links"][0], page["links"][0]);
    assert_eq!(
        update["links"][1]["entity_id"],
        page["links"][1]["entity_id"]
    );
    assert!(
        rows(&update["links"][1]["placements"])
            .contains(&json!({"scheme":"anidb","season":2,"episode":"1","absolute":"12"}))
    );
    check.service.cli(&import).await;
    assert_eq!(check.get(&route).await, update);
    assert_eq!(check.stub.count("/map/all"), 1);
    let folder = tempfile::tempdir().unwrap();
    let titles = folder.path().join("titles.xml.gz");
    let xml = r#"<animetitles><anime aid="16000"><title type="main" xml:lang="en">Expedition</title>
        <title type="official" xml:lang="ja">探検</title></anime>
        <anime aid="16004"><title type="main" xml:lang="ja">探検</title></anime></animetitles>"#;
    let mut gzip = GzEncoder::new(
        std::fs::File::create(&titles).unwrap(),
        Compression::default(),
    );
    gzip.write_all(xml.as_bytes()).unwrap();
    gzip.finish().unwrap();
    let sync = [
        "catalog",
        "sync-anime-titles",
        "--file",
        titles.to_str().unwrap(),
    ];
    assert_eq!(
        check.service.json(&sync).await,
        json!({"changed":true,"titles":3})
    );
    std::fs::write(&titles, "<animetitles><anime>").unwrap();
    check.service.cli_result(&sync, false).await;
    let choices = check
        .service
        .json(&["catalog", "anime-titles", "探検"])
        .await;
    assert_eq!(
        choices,
        check.get("/v1/anime/titles?q=%E6%8E%A2%E6%A4%9C").await
    );
    assert_eq!(
        rows(&choices)
            .iter()
            .map(|choice| choice["series"].clone())
            .collect::<Vec<_>>(),
        [json!([anime]), json!([])]
    );
    assert_eq!(
        check
            .get("/v1/search?kind=anime&q=%E6%8E%A2%E6%A4%9C")
            .await[0]["id"],
        anime
    );
    check
        .db
        .sql("UPDATE anidb_title_sync SET attempted_at=now()")
        .await;
    assert_eq!(
        check.service.json(&["catalog", "sync-anime-titles"]).await,
        json!({"changed":false,"titles":3})
    );
}

async fn franchise(check: &Check<'_>, anime: &str) {
    let path = format!("/v1/catalog/{anime}");
    let title = check.get(&path).await["record"]["title"].take();
    let calls = check.stub.paths();
    let folder = tempfile::tempdir().unwrap();
    let files=[(16000,"TV Series","Part One"),(16001,"TV Series","Part Two"),(16004,"Movie","Franchise Movie"),(16005,"OVA","Side Story"),(16006,"ONA","Online Special")]
        .map(|(id,category,title)| {
            let file=folder.path().join(format!("{id}.xml"));
            std::fs::write(&file,format!(r#"<anime id="{id}"><type>{category}</type><titles><title type="main">{title}</title>
                <title type="official" xml:lang="ja">テスト</title></titles>
                <relatedanime><anime id="16000" type="Prequel">Part One</anime></relatedanime></anime>"#)).unwrap();
            file
        });
    let import = async |file: &Path| {
        check
            .service
            .cli(&["catalog", "import", anime, "anidb", file.to_str().unwrap()])
            .await;
    };
    tokio::join!(
        import(&files[0]),
        import(&files[1]),
        import(&files[2]),
        import(&files[3]),
        import(&files[4])
    );
    let saved = check.get(&path).await;
    import(&files[4]).await;
    assert_eq!(saved, check.get(&path).await);
    assert_eq!(saved["record"]["title"], title);
    let result = check.get(&format!("{path}/links?relation=franchise")).await;
    let entries = rows(&result["links"]);
    assert_eq!(
        entries
            .iter()
            .map(|row| text(&row["role"]))
            .collect::<Vec<_>>(),
        ["TV Series", "TV Series", "Movie", "OVA", "ONA"]
    );
    assert_eq!(
        entries
            .iter()
            .map(|row| text(&row["entity_id"]))
            .collect::<BTreeSet<_>>()
            .len(),
        5
    );
    assert!(entries.iter().all(|row| row["titles"]["ja"] == "テスト"));
    assert_eq!(
        entries[1]["entity_id"],
        check.get(&format!("{path}/links?relation=cour")).await["links"][1]["entity_id"]
    );
    assert_eq!(
        entries[0]["entity_id"],
        check
            .get(&format!("{path}/links?relation=related_anime"))
            .await["links"][0]["entity_id"]
    );
    assert_eq!(check.stub.paths(), calls);
    assert!(saved["record"]["ids"].get("anidb").is_none());
    let source = check.get(&format!("{path}/sources")).await;
    assert_eq!(
        rows(&source["sources"])
            .iter()
            .filter(|row| row["provider"] == "anidb")
            .count(),
        5
    );
}
