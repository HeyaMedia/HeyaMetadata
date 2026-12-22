use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Method, StatusCode, Url, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::ClickHouse;
use crate::fixtures::Movies;
use crate::support::{Api, Database, Postgres, Service, eventually};

const DB: &str = "search_test";
const MARKERS: &str = "SELECT total FROM search_test.heya_mb_artist_rank_v2 WHERE marker=1";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn ids(value: &Value) -> Vec<Uuid> {
    rows(value)
        .iter()
        .map(|row| row["id"].as_str().unwrap().parse().unwrap())
        .collect()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

async fn insert(ch: &ClickHouse, table: &str, rows: &[Value]) {
    let body = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    ch.sql(&format!(
        "INSERT INTO {DB}.{table} FORMAT JSONEachRow\n{body}"
    ))
    .await;
}

fn visible(value: &Value) -> Value {
    json!({"token":value["token"],"entity_id":value["entity_id"],"language":value["language"],"version":value["version"]})
}

struct Mirror<'a> {
    batch: u128,
    key: u128,
    kind: &'a str,
    name: &'a str,
    alias: &'a str,
    date: &'a str,
    credits: &'a [u128],
    album: Option<u128>,
    deezer: &'a [u128],
}

impl Mirror<'_> {
    fn row(self) -> Value {
        let Self {
            batch,
            key,
            kind,
            name,
            alias,
            date,
            credits,
            album,
            deezer,
        } = self;
        let relations = deezer.iter().map(|id|json!({"target-type":"url","type":"free streaming","url":{"resource":format!("https://www.deezer.com/artist/{id}")}})).collect::<Vec<_>>();
        let body = json!({"id":uid(key),"name":name,"hidden":"internal","relations":relations});
        json!({"batch":uid(batch),"sequence":batch as u32,"kind":kind,"mbid":uid(key),"date":date,"title":name,"search_text":format!("{name}\n{alias}").to_lowercase(),
            "credits":credits.iter().copied().map(uid).collect::<Vec<_>>(),"album_group":album.map(uid),"description":if kind == "artist" {"An artist"} else {""},"body":body.to_string()})
    }
}

fn artist<'a>(
    batch: u128,
    key: u128,
    name: &'a str,
    alias: &'a str,
    deezer: &'a [u128],
) -> Mirror<'a> {
    Mirror {
        batch,
        key,
        kind: "artist",
        name,
        alias,
        date: "",
        credits: &[],
        album: None,
        deezer,
    }
}

fn group<'a>(
    batch: u128,
    key: u128,
    name: &'a str,
    date: &'a str,
    credits: &'a [u128],
) -> Mirror<'a> {
    Mirror {
        batch,
        key,
        kind: "release-group",
        name,
        alias: "",
        date,
        credits,
        album: None,
        deezer: &[],
    }
}

fn bare<'a>(
    key: u128,
    kind: &'a str,
    name: &'a str,
    date: &'a str,
    album: Option<u128>,
) -> Mirror<'a> {
    Mirror {
        batch: 1,
        key,
        kind,
        name,
        alias: "",
        date,
        credits: &[],
        album,
        deezer: &[],
    }
}

async fn mirror(ch: &ClickHouse) -> Value {
    let rows = [
        artist(1, 21, "Former", "Oldest alias", &[91]),
        artist(1, 22, "Café North", "Nordlys", &[92]),
        group(1, 23, "North Star", "2020-06-01", &[21]),
        bare(24, "recording", "夜", "", None),
        bare(25, "work", "North Sky", "", None),
        artist(1, 26, "Two Acts", "", &[93, 94]),
        artist(1, 27, "Two Acts", "", &[95]),
        artist(1, 28, "Future Artist", "Dr. Peacock", &[]),
        artist(1, 29, "Upcoming", "", &[]),
        bare(30, "label", "North Press", "", None),
        group(1, 41, "Debut", "2021", &[22]),
        bare(42, "release", "Anniversary Edition", "2024-01-03", Some(41)),
        bare(43, "release", "Next Edition", "2999-01-01", Some(41)),
        group(1, 44, "Scheduled Debut", "2999-01", &[28, 29]),
        group(1, 45, "Festival", "2020", &[26, 27]),
        group(1, 46, "Changed Credit", "2025", &[21]),
        artist(2, 21, "Middle", "Old alias", &[]),
        artist(3, 21, "North", "New alias", &[]),
        group(3, 46, "Changed Credit", "2025", &[28]),
        artist(4, 21, "Uncommitted", "Staged alias", &[96]),
        group(4, 46, "Changed Credit", "2026", &[21]),
    ]
    .map(Mirror::row);
    insert(ch, "heya_musicbrainz", &rows).await;
    let batches = [(1, 16), (2, 1), (3, 2)]
        .map(|(i, count)| json!({"id":uid(i),"sequence":i as u32,"delta":i>1,"records":count}));
    let manifest = json!({"version":3,"checkpoint":{"snapshot":1,"sequence":3,"kinds":["artist","release-group","release","recording","work","label"]},
        "batches":batches,"gaps":{},"retired":{}});
    insert(
        ch,
        "heya_mb_head",
        &[json!({"id":1,"version":3,"manifest":manifest.to_string()})],
    )
    .await;
    manifest
}

fn saved(
    key: u128,
    kind: &str,
    title: &str,
    date: &str,
    genre: &str,
    identity: (&str, &str),
    version: u32,
) -> Value {
    let (provider, external) = identity;
    let links = if provider == "tmdb" {
        json!([{"relation":"studio","title":"Polar Pictures","target":{"kind":"company","scheme":"tmdb","value":"12"}}])
    } else {
        json!([])
    };
    let mut names = vec![title.to_lowercase(), title.to_lowercase().replace(' ', "")];
    let localized = if kind == "movie" {
        names.push("nordlys".into());
        json!({"da-DK":{"title":{"value":"Nordlys","source":"tmdb"}}})
    } else {
        json!({})
    };
    let search = format!("{}\n{}\n{external}", names.join("\n"), uid(key));
    let body =
        json!({"title":title,"genres":[genre],"artwork":[],"ratings":[],"overview":"Overview"});
    json!({"token":uid(key*100+u128::from(version)),"entity_id":uid(key),"language":"en-US","kind":kind,"title":title,"date":date,
        "revision":version,"version":version,"names":names,"search_text":search,"providers":[provider],"genres":[genre],
        "mbid":(provider=="musicbrainz").then_some(external),"links":links.to_string(),"localized":localized.to_string(),"body":body.to_string()})
}

async fn docs(ch: &ClickHouse) {
    let mut docs = [
        saved(
            31,
            "artist",
            "North",
            "2001",
            "Rock",
            ("musicbrainz", &uid(21).to_string()),
            1,
        ),
        saved(
            32,
            "movie",
            "Forgotten",
            "1999",
            "Drama",
            ("tmdb", "9901"),
            1,
        ),
        saved(
            32,
            "movie",
            "North Sea",
            "2003",
            "Drama",
            ("tmdb", "9901"),
            2,
        ),
        saved(
            33,
            "tv",
            "North River",
            "2005",
            "Drama",
            ("tmdb", "9902"),
            1,
        ),
        saved(
            34,
            "release_group",
            "Northern Rain",
            "2010",
            "Rock",
            ("deezer", "99"),
            1,
        ),
        saved(
            35,
            "tv",
            "Never visible",
            "2020",
            "Mystery",
            ("tmdb", "88"),
            1,
        ),
        saved(
            36,
            "artist",
            "Local Artist",
            "2006",
            "Pop",
            ("deezer", "123"),
            1,
        ),
        saved(
            37,
            "release",
            "Local Edition",
            "2022-05-01",
            "Pop",
            ("deezer", "124"),
            1,
        ),
    ];
    docs[0]["links"]=json!(json!([{"relation":"release_group","date":"2023-08-03"},{"relation":"store_release","date":"2999-01-01"}]).to_string());
    docs[6]["links"] = json!(json!([{"relation":"store_release","date":"2020"}]).to_string());
    docs[7]["links"] = json!(json!([{"relation":"artist_credit","entity_id":uid(36)}]).to_string());
    insert(ch, "heya_catalog_docs", &docs).await;
    let visible = docs
        .iter()
        .filter(|row| row["entity_id"] != json!(uid(35)))
        .map(visible)
        .collect::<Vec<_>>();
    insert(ch, "heya_visible", &visible).await;
}

fn fields<'a>(page: &'a str, attr: &str) -> Vec<&'a str> {
    page.split(attr)
        .skip(1)
        .map(|part| part.split_once('"').unwrap().0)
        .collect()
}

fn tiles(page: &str) -> Vec<Uuid> {
    fields(page, "class=\"tile\" href=\"/catalog/")
        .into_iter()
        .map(|id| id.parse().unwrap())
        .collect()
}

fn card(page: &str, id: u128) -> &str {
    page.split_once(&format!("class=\"tile\" href=\"/catalog/{}\"", uid(id)))
        .unwrap()
        .1
        .split_once("</a>")
        .unwrap()
        .0
}

async fn artist_previews(ch: &ClickHouse, db: &Database<'_>) {
    let fixture = Movies::start().await;
    let cache = tempfile::tempdir().unwrap();
    let mut service = ch.service(db.url(), DB);
    service.settings.extend([
        ("HEYA_METADATA_MUSICBRAINZ_READ", "true".into()),
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        (
            "HEYA_METADATA_DATA_DIR",
            cache.path().to_str().unwrap().into(),
        ),
    ]);
    let running = service.start("serve").await;
    let api = running.api();
    let page = api.get("/catalog?group=music", 200).await;
    let portrait = card(page.text(), 22);
    assert!(portrait.contains("Artist image from Deezer") && portrait.contains("data-cover="));
    assert!(card(page.text(), 26).contains("Release cover from Cover Art Archive"));
    assert!(!card(page.text(), 21).contains("Deezer"));
    assert!(!card(page.text(), 29).contains("<img"));
    assert!(fixture.empty());
    assert!(!page.text().contains("api.deezer.com"));
    let image = fields(portrait, "src=\"")
        .into_iter()
        .find(|url| url.starts_with("/images/v1/"))
        .unwrap();
    let cover = fields(portrait, "data-cover=\"")[0];
    fixture.route(
        "/preview",
        StatusCode::NOT_FOUND,
        json!({}),
        header::HeaderMap::new(),
    );
    for _ in 0..2 {
        let missing = api.get(image, 404).await;
        assert!(
            missing.headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("max-age=300")
        );
    }
    let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
    fixture.image("/preview", png, Duration::ZERO);
    for expected in ["miss", "hit"] {
        let reply = api.get(cover, 200).await;
        assert_eq!(&reply.body[8..12], b"WEBP");
        assert_eq!(reply.headers["x-heya-image-cache"], expected);
    }
    assert_eq!(
        fixture.paths(),
        std::collections::HashMap::from([("/preview".to_owned(), 2)])
    );
    running.stop().await;
}

struct Search<'a> {
    api: Api,
    token: String,
    service: &'a Service,
    ch: &'a ClickHouse,
}

fn query(path: &str, values: &[(&str, &str)]) -> String {
    let mut url = Url::parse(&format!("http://localhost{path}")).unwrap();
    url.query_pairs_mut().extend_pairs(values.iter().copied());
    format!("{path}?{}", url.query().unwrap())
}

impl Search<'_> {
    async fn get(&self, path: &str) -> Value {
        self.api.authenticated(&self.token, path, 200).await
    }

    async fn search(&self, term: &str, params: &[(&str, &str)]) -> Value {
        let values = std::iter::once(("q", term))
            .chain(params.iter().copied())
            .collect::<Vec<_>>();
        self.get(&query("/v1/search", &values)).await
    }

    async fn page(&self, path: &str) -> String {
        self.api.get(path, 200).await.text().to_owned()
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable ClickHouse and PostgreSQL"]
async fn indexed_catalog_search_and_artist_publication() {
    let pg = Postgres::start("512m").await;
    let db = pg.database(DB).await;
    let ch = ClickHouse::start().await;
    ch.sql("CREATE DATABASE search_test").await;
    let mut service = ch.service(db.url(), DB);
    service
        .settings
        .insert("HEYA_METADATA_MUSICBRAINZ_READ", "true".into());
    service.cli(&["migrate"]).await;
    service.cli(&["archive", "enable"]).await;
    let token = service.cli(&["client", "add", "search"]).await;
    let manifest = mirror(&ch).await;
    let worker = service.start("worker").await;
    eventually("artist rank index", async || {
        (ch.sql("EXISTS TABLE search_test.heya_mb_artist_rank_v2")
            .await
            == "1"
            && ch.sql(MARKERS).await == "6")
            .then_some(())
    })
    .await;
    worker.stop().await;
    for (artist, group) in [(22, 41), (28, 46)] {
        assert_eq!(
            ch.sql(&format!(
                "SELECT cover_group FROM search_test.heya_mb_artist_rank_v2 WHERE mbid='{}'",
                uid(artist)
            ))
            .await,
            uid(group).to_string()
        );
    }
    docs(&ch).await;
    artist_previews(&ch, &db).await;
    for table in ["heya_catalog", "heya_musicbrainz"] {
        let plan = ch.sql(&format!("EXPLAIN indexes=1 SELECT title FROM {DB}.{table} WHERE hasAllTokens(search_text,'north') AND position(search_text,'north')>0 SETTINGS use_skip_indexes_on_data_read=0")).await;
        assert!(plan.contains("Name: ft"), "{plan}");
    }
    let server = service.start("serve").await;
    let search = Search {
        api: server.api(),
        token,
        service: &service,
        ch: &ch,
    };
    indexed_api(&search).await;
    catalogue(&search).await;
    changes(&search, manifest).await;
    server.stop().await;
    assert_eq!(db.sql("SELECT count(*) FROM projection").await, "0");
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, "0");
    coverage_pages(&service, &db, &ch).await;
    seeded(&pg, &ch).await;
}

async fn indexed_api(check: &Search<'_>) {
    for term in [
        "Oldest alias",
        "Old alias",
        "Staged alias",
        "Former",
        "Middle",
        "Forgotten",
        "Never visible",
        "Uncommitted",
        "internal",
        "rth north",
        "%_",
        "990",
    ] {
        assert_eq!(check.search(term, &[]).await, json!([]), "{term}");
    }
    let hits = check.search("NORTH", &[]).await;
    assert_eq!(rows(&hits).len(), 7, "{hits}");
    assert_eq!(hits[0]["id"], json!(uid(31)));
    assert_eq!(hits[0]["musicbrainz"], json!(uid(21)));
    assert!(
        rows(&hits)
            .iter()
            .all(|hit| [21, 23, 25].iter().all(|n| hit["id"] != json!(uid(*n))))
    );
    for hit in rows(&hits) {
        assert!(hit.as_object().unwrap().keys().all(|key| {
            ["id", "kind", "date", "title", "candidate", "musicbrainz"].contains(&key.as_str())
        }));
    }
    assert_eq!(
        hits,
        check.service.json(&["catalog", "search", "NORTH"]).await
    );
    let mut paged = Vec::new();
    for offset in [0, 2, 4, 6] {
        paged.extend(
            rows(
                &check
                    .search("north", &[("limit", "2"), ("offset", &offset.to_string())])
                    .await,
            )
            .iter()
            .cloned(),
        );
    }
    assert_eq!(hits, json!(paged));
    let linked = check.search("new alias", &[]).await;
    assert_eq!(linked[0]["musicbrainz"], json!(uid(21)));
    assert_eq!(linked[0]["id"], json!(uid(31)));
    assert_eq!(
        check.search("nordlys", &[("kind", "artist")]).await[0]["title"],
        "Café North"
    );
    assert_eq!(check.search("café", &[]).await[0]["id"], json!(uid(22)));
    assert_eq!(
        check.search("夜", &[]).await[0]["musicbrainz"],
        json!(uid(24))
    );
    assert_eq!(
        check.search(&uid(25).to_string(), &[]).await[0]["kind"],
        "work"
    );
    assert_eq!(
        check
            .search("north", &[("kind", "release_group"), ("year", "2020")])
            .await[0]["musicbrainz"],
        json!(uid(23))
    );
    assert_eq!(
        check
            .search("north", &[("kind", "movie"), ("language", "da")])
            .await[0]["title"],
        "Nordlys"
    );
    for (term, id) in [("north-sea", 32), ("9901", 32), (&uid(33).to_string(), 33)] {
        assert_eq!(check.search(term, &[]).await[0]["id"], json!(uid(id)));
    }
    let discovery = check
        .api
        .post(
            &check.token,
            "/v1/discoveries",
            &json!({"kind":"artist","query":"Café"}),
            200,
        )
        .await;
    assert_eq!(discovery["state"], "no_match");
}

async fn catalogue(check: &Search<'_>) {
    for (path, title) in [
        ("/catalog?group=tv&q=north", "North River"),
        ("/catalog?provider=tmdb&genre=drama", "North Sea"),
        ("/catalog/tiles?group=movies&q=north", "North Sea"),
        ("/genres", "Drama"),
        ("/genres/drama", "North Sea"),
        ("/music/genres", "Rock"),
        ("/music/genres/rock", "Northern Rain"),
        ("/studios", "Polar Pictures"),
        ("/studios/tmdb/company/12", "North Sea"),
    ] {
        assert!(
            check.page(path).await.contains(title),
            "missing {title} on {path}"
        );
    }
    let rendered = check.page("/catalog?q=north").await;
    for absent in [
        "North Star".into(),
        "mb-results".into(),
        format!("/catalog/{}", uid(30)),
        "Northern Rain".into(),
        format!("/catalog/{}", uid(31)),
    ] {
        assert!(!rendered.contains(&absent), "unexpected {absent}");
    }
    assert!(
        rendered.contains("North Sea")
            && rendered.contains("North River")
            && rendered.contains(&format!("/catalog/{}", uid(21)))
    );
    let alias = check.page("/catalog?q=new+alias").await;
    assert!(alias.contains(&format!("href=\"/catalog/{}", uid(21))) && alias.contains("North"));
    let suggestions = check.get("/catalog/suggest?q=north").await;
    let suggestions = rows(&suggestions["results"]);
    assert_eq!(
        suggestions
            .iter()
            .filter(|hit| hit["title"] == "North")
            .count(),
        1
    );
    assert!(
        suggestions
            .iter()
            .any(|hit| hit["href"] == format!("/catalog/{}", uid(21)))
    );
    assert!(
        suggestions
            .iter()
            .all(|hit| hit["href"] != format!("/catalog/{}", uid(23)))
    );
    let same = check.get("/catalog/suggest?q=Two+Acts").await;
    let links = rows(&same["results"])
        .iter()
        .map(|row| row["href"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        links,
        BTreeSet::from([
            format!("/catalog/{}", uid(26)),
            format!("/catalog/{}", uid(27))
        ])
    );
    assert_eq!(
        check.get("/catalog/suggest?q=Local+Artist").await["results"][0]["href"],
        format!("/catalog/{}", uid(36))
    );
    let music = check.page("/catalog?group=music").await;
    assert_eq!(check.ch.sql(MARKERS).await, "6");
    let order = [28, 22, 21, 36, 27, 26, 29].map(uid);
    assert_eq!(tiles(&music), order);
    for term in ["dr peacock", "dr. peacock", "DR-PEACOCK", "Dr.  Peacock"] {
        assert_eq!(
            tiles(&check.page(&query("/catalog", &[("q", term)])).await),
            [uid(28)]
        );
        assert_eq!(
            check.search(term, &[("kind", "artist")]).await[0]["musicbrainz"],
            json!(uid(28))
        );
        assert_eq!(
            check.get(&query("/catalog/suggest", &[("q", term)])).await["results"][0]["href"],
            format!("/catalog/{}", uid(28))
        );
    }
    assert_eq!(
        tiles(&check.page("/catalog?group=music&q=dr+peacock").await),
        [uid(28)]
    );
    assert!(music.contains("<span class=\"total\">7</span>"));
    for date in ["2024-01-03", "2023-08-03", "2022-05-01"] {
        assert!(music.contains(&format!("Latest {date}")));
    }
    assert!(!music.contains("Latest 2999"));
    let mut paged = Vec::new();
    for offset in [0, 2, 4, 6] {
        paged.extend(tiles(
            &check
                .page(&format!(
                    "/catalog/tiles?group=music&limit=2&offset={offset}"
                ))
                .await,
        ));
    }
    assert_eq!(paged, order);
    assert_eq!(
        tiles(&check.page("/catalog?group=music&sort=oldest").await),
        [26, 27, 36, 21, 22, 28, 29].map(uid)
    );
    assert_eq!(
        tiles(&check.page("/catalog?group=music&sort=title").await),
        [22, 28, 36, 21, 26, 27, 29].map(uid)
    );
    assert!(
        tiles(
            &check
                .page("/catalog/tiles?group=music&limit=2&offset=100001")
                .await
        )
        .is_empty()
    );
    assert_eq!(
        check.get("/v1/studios?q=polar").await["items"][0]["titles"],
        2
    );
    let studio = check.get("/v1/studios/tmdb/company/12?limit=1").await;
    assert_eq!(studio["next"], 1);
    assert_eq!(studio["items"][0]["id"], json!(uid(33)));
    assert_eq!(
        check.get("/v1/genres").await["items"],
        json!([{"name":"Drama","titles":2}])
    );
    assert_eq!(
        check.get("/v1/genres?group=music").await["items"],
        json!([{"name":"Pop","titles":1},{"name":"Rock","titles":2}])
    );
    assert_eq!(
        check
            .get("/v1/genres/titles?genre=drama&group=movies")
            .await["items"][0]["id"],
        json!(uid(32))
    );
    check.page("/").await;
}

async fn changes(check: &Search<'_>, mut manifest: Value) {
    assert!(tiles(&check.page("/catalog?q=staged+alias").await).is_empty());
    manifest["version"] = json!(4);
    manifest["checkpoint"]["sequence"] = json!(4);
    manifest["batches"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":uid(4),"sequence":4,"delta":true,"records":2}));
    insert(
        check.ch,
        "heya_mb_head",
        &[json!({"id":1,"version":4,"manifest":manifest.to_string()})],
    )
    .await;
    let updated = check.page("/catalog?group=music").await;
    assert_eq!(tiles(&updated), [21, 22, 36, 27, 26, 29, 28].map(uid));
    assert!(card(&updated, 21).contains("Artist image from Deezer"));
    assert!(!card(&updated, 28).contains("<img"));
    assert_eq!(check.search("staged alias", &[]).await[0]["title"], "North");
    assert_eq!(
        tiles(&check.page("/catalog?q=staged+alias").await),
        [uid(21)]
    );
    for query in ["wo+ac", "two+acts"] {
        assert_eq!(
            tiles(&check.page(&format!("/catalog?q={query}")).await),
            [uid(26), uid(27)]
        );
    }
    let mut enriched = saved(
        39,
        "artist",
        "Two Acts",
        "",
        "Pop",
        ("musicbrainz", &uid(27).to_string()),
        5,
    );
    enriched["providers"] = json!(["musicbrainz", "apple", "deezer"]);
    let mut body: Value = serde_json::from_str(enriched["body"].as_str().unwrap()).unwrap();
    body["artwork"] = json!([{"id":"saved","source":"fanart","category":"artistthumb","path":"https://assets.fanart.tv/fanart/portrait.jpg"}]);
    enriched["body"] = json!(body.to_string());
    let publication = visible(&enriched);
    insert(check.ch, "heya_catalog_docs", &[enriched]).await;
    insert(check.ch, "heya_visible", &[publication]).await;
    assert_eq!(
        tiles(&check.page("/catalog?q=Two+Acts").await),
        [uid(27), uid(26)]
    );
    let music = check.page("/catalog?group=music").await;
    let saved = card(&music, 27);
    assert!(saved.contains("<img") && !saved.contains("Deezer") && !saved.contains("data-cover="));
    assert_eq!(
        tiles(
            &check
                .page("/catalog/tiles?q=two+acts&limit=1&offset=1")
                .await
        ),
        [uid(26)]
    );
    assert_eq!(
        check.get("/catalog/suggest?q=Two+Acts").await["results"][0]["href"],
        format!("/catalog/{}", uid(27))
    );
}

async fn coverage_pages(service: &Service, db: &Database<'_>, ch: &ClickHouse) {
    let mut documents = Vec::new();
    let mut keys = Vec::new();
    for key in 501..567 {
        let id = uid(key);
        let kind = if key < 566 { "artist" } else { "release_group" };
        keys.push(format!("('{id}','{kind}')"));
        let links = if key == 501 {
            json!([{"relation":"release_group","title":"Shared","entity_id":uid(566),"target":{"kind":"release_group","scheme":"musicbrainz","value":uid(900)}}])
        } else {
            json!([])
        };
        let body = json!({"title":key.to_string(),"detail":{"kind":kind,"data":{}},"artwork":[]});
        documents.push(json!({"token":uid(1000+key),"entity_id":id,"language":"und","revision":1,"version":1,"kind":kind,"names":[],"localized":"{}","body":body.to_string(),"links":links.to_string()}));
    }
    db.sql(&format!("INSERT INTO entity (id,kind) VALUES {};
        INSERT INTO projection(entity_id,language,revision,body,links,names) SELECT id,'und',1,'{{}}','[]','{{}}' FROM entity;
        INSERT INTO claim(kind,scheme,value,entity_id) VALUES ('release_group','musicbrainz','{}','{}');
        INSERT INTO dependency(source,target) VALUES ('{}','{}')",keys.join(","),uid(900),uid(566),uid(501),uid(566))).await;
    insert(ch, "heya_catalog_docs", &documents).await;
    insert(
        ch,
        "heya_visible",
        &documents.iter().map(visible).collect::<Vec<_>>(),
    )
    .await;
    let report = service
        .json(&[
            "catalog", "coverage", "--domain", "music", "--offset", "63", "--limit", "2",
        ])
        .await;
    let kinds = rows(&report["entities"])
        .iter()
        .map(|row| {
            (
                row["kind"].as_str().unwrap(),
                row["with_detail"].as_u64().unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        kinds,
        BTreeMap::from([("artist", 65), ("release_group", 1)])
    );
    let artwork = rows(&report["gaps"])
        .iter()
        .find(|row| row["gap"] == "artwork")
        .unwrap();
    assert_eq!(artwork["total"], 65);
    assert!(artwork["next_offset"].is_null());
    assert_eq!(ids(&artwork["items"]), [uid(564), uid(565)]);
}

async fn seeded(pg: &Postgres, ch: &ClickHouse) {
    let db = pg.database("search_seed").await;
    ch.sql("CREATE DATABASE search_seed").await;
    let fixture = Movies::start().await;
    fixture.reply(
        11,
        200,
        json!({"title":"Field Day","original_language":"en"}),
    );
    fixture.reply(12,200,json!({"title":"Field Trip","original_language":"en","credits":{"cast":[{"id":100,"name":"Featured Actor","order":1,"character":"Host"}]}}));
    let mut service = ch.service(db.url(), "search_seed");
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    service.cli(&["archive", "enable"]).await;
    let token = service.cli(&["client", "add", "search-seed"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    let first = api.discover(&token, "movie", "11").await;
    let second = api.discover(&token, "movie", "12").await;
    worker.stop().await;
    running.stop().await;
    assert_eq!(
        db.sql("SELECT count(*) FROM projection WHERE body ? 'title'")
            .await,
        "0"
    );
    assert_eq!(service.json(&["catalog", "reindex-names"]).await, 0);
    let totals = json!([{"domain":"movie","kind":"movie","total":2,"with_detail":2}]);
    assert_eq!(
        service.json(&["catalog", "coverage"]).await["entities"],
        totals
    );
    assert_eq!(
        service
            .json(&["catalog", "coverage", "--domain", "movie"])
            .await["entities"],
        totals
    );
    assert_eq!(
        service.json(&["catalog", "coverage", "--id", &first]).await["entities"][0]["with_detail"],
        1
    );
    let plan = service
        .json(&[
            "catalog",
            "coverage-plan",
            "--id",
            &first,
            "--limit",
            "10",
            "--provider",
            "fanart",
        ])
        .await;
    assert_eq!(plan["entries"][0]["id"], first);
    assert_eq!(plan["entries"][0]["gap"], "artwork");
    let running = service.start("serve").await;
    let api = running.api();
    assert_eq!(
        ids(&api.authenticated(&token, "/v1/search?q=field", 200).await),
        [
            first.parse::<Uuid>().unwrap(),
            second.parse::<Uuid>().unwrap()
        ]
    );
    let ranked = api
        .post(
            &token,
            "/v1/discoveries",
            &json!({"kind":"movie","query":"Field","hints":{"cast":"Featured Actor"}}),
            200,
        )
        .await;
    assert_eq!(ranked["candidates"][0]["id"], second);
    let activity = api.get("/stats/activity", 200).await.json();
    assert_eq!(
        rows(&activity["jobs"])
            .iter()
            .map(|job| job["title"].as_str().unwrap())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["Field Day", "Field Trip"])
    );
    let public = api
        .send(
            api.request(Method::GET, "/stats/activity", None)
                .header(header::HOST, "invalid.example"),
            200,
        )
        .await
        .json();
    assert!(
        rows(&public["jobs"])
            .iter()
            .all(|job| job["entity_id"].is_null()
                && job["title"].is_null()
                && job.get("language").is_none())
    );
    running.stop().await;
}
