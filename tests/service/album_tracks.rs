use std::collections::{BTreeSet, HashMap};

use reqwest::{Method, StatusCode, header};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Reply, Service, eventually};

const DATE: &str = "2024-07-10";
const SONGS: [&str; 3] = ["Snow", "Rain", "Clouds"];
const JA_SONGS: [&str; 3] = ["雪", "雨", "雲"];
const DEEZER: &str = "/album/62";
const SIGNED: &str = "https://cdnt-preview.dzcdn.net/api/1/audio.mp3?hdnea=synthetic-ticket";
const AGENT: &str = "Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Version/17.0 Safari/605.1.15";

fn mbid(n: u128) -> Uuid {
    Uuid::from_u128(0x00000000_0000_4000_8000_000000000000 + n)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn attrs<'a>(html: &'a str, prefix: &str) -> Vec<&'a str> {
    html.split(prefix)
        .skip(1)
        .map(|part| part.split_once('"').unwrap().0)
        .collect()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn sources(stub: &Movies) -> Value {
    let album =
        json!({"id":mbid(2),"title":"Sky","first-release-date":DATE,"primary-type":"Album"});
    let mut artist = json!({"id":mbid(1),"name":"Singer","release-groups":[album]});
    artist["relations"] = json!([{"url":{"resource":"https://music.apple.com/artist/51"}},{"url":{"resource":"https://www.deezer.com/artist/61"}}]);
    stub.document(&format!("/ws/2/artist/{}", mbid(1)), artist);
    let credit = json!([{"artist":{"id":mbid(1),"name":"Singer"},"name":"Singer"}]);
    let edition = json!({"id":mbid(3),"title":"空","date":DATE,"artist-credit":credit});
    let mut group = album.clone();
    group["releases"] = json!([edition]);
    group["artist-credit"] = credit;
    group["aliases"] = json!([{"name":"空","locale":"ja","primary":true}]);
    stub.document(&format!("/ws/2/release-group/{}", mbid(2)), group);
    let mut apple = vec![
        json!({"collectionName":"Sky","wrapperType":"collection","collectionId":52,"artistName":"Singer","artistId":51,"releaseDate":DATE}),
    ];
    apple.extend((1..=3).zip(SONGS).map(|(n,name)|json!({"wrapperType":"track","kind":"song","collectionId":52,"trackId":n+100,"trackName":name,"trackNumber":n,"trackTimeMillis":n*10000+180100,"artistName":"Singer"})));
    stub.document("/lookup", json!({"results":apple}));
    let deezer = (1..=3).zip(SONGS).map(|(n,name)|json!({"id":n+200,"title":name,"duration":n*10+180,"isrc":format!("JPAAA240000{n}")})).collect::<Vec<_>>();
    let deezer = json!({"id":62,"title":"Sky","release_date":DATE,"artist":{"id":61,"name":"Singer"},"tracks":{"data":deezer}});
    stub.document(DEEZER, deezer.clone());
    let mut release = edition;
    release["release-group"] = album;
    release["relations"] = json!([{"url":{"resource":"https://www.deezer.com/album/62"}}]);
    let tracks = (1..=3)
        .zip(JA_SONGS)
        .map(|(n, name)| {
            json!({"id":mbid(n+40),"title":name,"position":n,"length":n*10000+180110,
        "recording":{"title":name,"id":mbid(n+10),"isrcs":[format!("JPAAA240000{n}")]}})
        })
        .collect::<Vec<_>>();
    release["media"] = json!([{"position":1,"track-count":3,"tracks":tracks}]);
    stub.document(&format!("/ws/2/release/{}", mbid(3)), release);
    deezer
}

struct Check<'a> {
    api: Api,
    service: &'a Service,
    stub: &'a Movies,
    db: &'a Database<'a>,
    origin: String,
    token: String,
}

impl Check<'_> {
    async fn get(&self, path: &str) -> Value {
        self.api.authenticated(&self.token, path, 200).await
    }

    async fn post(&self, path: &str, action: &str, origin: Option<&str>, status: u16) -> Reply {
        let mut req = self
            .api
            .request(Method::POST, path, Some(&self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}");
        if !action.is_empty() {
            req = req.header("x-heya-local", action);
        }
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        self.api.send(req, status).await
    }

    async fn click(&self, path: &str, action: &str) -> Value {
        let reply = self.post(path, action, Some(&self.origin), 200).await;
        assert!(
            reply.headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store")
        );
        reply.json()
    }

    async fn fetch(&self, kind: &str, scheme: &str, id: &str) -> String {
        self.api.discover_by(&self.token, kind, scheme, id).await
    }

    async fn html(&self, path: &str) -> String {
        self.api.get(path, 200).await.text().to_owned()
    }

    async fn simultaneous(&self, path: &str, action: &'static str, count: usize) {
        let mut group = JoinSet::new();
        for _ in 0..count {
            let (api, path, token, origin) = (
                self.api.clone(),
                path.to_owned(),
                self.token.clone(),
                self.origin.clone(),
            );
            group.spawn(async move {
                api.send(
                    api.request(Method::POST, &path, Some(&token))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::ORIGIN, origin)
                        .header("x-heya-local", action)
                        .body("{}"),
                    200,
                )
                .await
            });
        }
        while let Some(joined) = group.join_next().await {
            let reply = joined.unwrap();
            let body = reply.json();
            assert!(matches!(text(&body["state"]), "pending" | "ready"));
            assert!(
                reply.headers[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("no-store")
            );
        }
    }
}

struct Album {
    singer: String,
    group: String,
    apple: String,
    deezer: String,
    release: String,
}

impl Album {
    async fn page(&self, check: &Check<'_>, id: &str, language: &str) -> String {
        check
            .html(&format!(
                "/catalog/{id}?from={}&language={language}",
                self.singer
            ))
            .await
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn album_tracks_previews_and_public_catalog() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let deezer = sources(&stub);
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "albums"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = running.api();
    let origin = api
        .get("/health/live", 200)
        .await
        .url
        .origin()
        .ascii_serialization();
    let check = Check {
        api,
        service: &service,
        stub: &stub,
        db: &db,
        origin,
        token,
    };
    let singer = check
        .fetch("artist", "musicbrainz", &mbid(1).to_string())
        .await;
    let group = check
        .fetch("release_group", "musicbrainz", &mbid(2).to_string())
        .await;
    let editions = check
        .get(&format!("/v1/catalog/{group}/links?relation=release"))
        .await;
    let release = text(&editions["links"][0]["entity_id"]).to_owned();
    let apple = check.fetch("release", "apple", "52").await;
    let deezer_id = check.fetch("release", "deezer", "62").await;
    assert_eq!(
        BTreeSet::from([&group, &release, &apple, &deezer_id]).len(),
        4
    );
    let album = Album {
        singer,
        group,
        release,
        apple,
        deezer: deezer_id,
    };
    publication(&check, &album).await;
    let html = album.page(&check, &album.group, "en-US").await;
    audio(&check, &album, &html, deezer).await;
    youtube(&check, &album, &html).await;
    worker.stop().await;
    running.stop().await;
    public_catalog(&check, &album).await;
}

async fn publication(check: &Check<'_>, album: &Album) {
    let before = album.page(check, &album.group, "en-US").await;
    assert_eq!(before.matches("class=\"track-no\"").count(), 3);
    assert!(!before.contains("class=\"versions\""));
    assert_eq!(before.matches("data-title-source=\"deezer\"").count(), 3);
    let endpoint = format!("/ws/2/release/{}", mbid(3));
    assert_eq!(check.stub.count(&endpoint), 0);
    let lookup = format!("/catalog/{}/lookup/{}", album.group, album.release);
    assert!(before.contains(&lookup));
    assert_eq!(check.click(&lookup, "lookup").await, "pending");
    eventually("linked release publication", async || {
        (check.get(&lookup).await == "ready").then_some(())
    })
    .await;
    assert_eq!(check.stub.count(&endpoint), 1);
    let path = format!("/v1/catalog/{}", album.release);
    let entry = check.get(&path).await;
    assert_eq!(entry["record"]["ids"], json!({"musicbrainz":mbid(3)}));
    assert_eq!(
        check.get(&format!("/v1/catalog/{}", album.deezer)).await["record"]["ids"],
        json!({"deezer":"62"})
    );
    assert!(
        text(&check.get(&format!("{path}/links?relation=url")).await["links"][0]["title"])
            .ends_with("/62")
    );
    check
        .service
        .cli(&["catalog", "rebuild", &album.release])
        .await;
    assert_eq!(check.get(&path).await, entry);
    let choices = check
        .api
        .post(
            &check.token,
            "/v1/discoveries",
            &json!({"kind":"release","ids":{"musicbrainz":mbid(3),"deezer":"62"}}),
            200,
        )
        .await;
    assert_eq!(choices["state"], "needs_selection");
    let state = "SELECT head,(SELECT count(*) FROM river_job) FROM stream";
    let saved = check.db.sql(state).await;
    let calls = check.stub.paths();
    for id in [&album.group, &album.apple, &album.deezer, &album.release] {
        let html = album.page(check, id, "en-US").await;
        assert!(!html.contains(&lookup) && !html.contains("class=\"versions\""));
        for expected in [
            "<b dir=\"auto\">雪</b>",
            "<small dir=\"auto\">Snow</small>",
            "<option value=\"musicbrainz\" selected>MusicBrainz</option>",
            "id=\"track-source\"",
        ] {
            assert!(html.contains(expected), "album {id} missing {expected}");
        }
        assert!(!html.contains("<details class=\"tracklist\""));
        let tracks = html
            .split("<li data-title-source=\"musicbrainz\"><a class=\"song\"")
            .skip(1)
            .map(|part| part.split_once("</li>").unwrap().0)
            .collect::<Vec<_>>();
        assert_eq!(tracks.len(), 3, "album {id}");
        for track in tracks {
            assert_eq!(
                attrs(track, "data-provider=\""),
                ["musicbrainz", "deezer", "apple"]
            );
            assert_eq!(track.matches("data-preview=").count(), 1);
            assert_eq!(track.matches("data-youtube=").count(), 1);
            let href = attrs(track, " href=\"")[0];
            assert!(track.contains(&format!("data-href=\"{href}\"")));
            assert!(track.contains(&format!("data-artist-href=\"/catalog/{}\"", album.singer)));
            assert_eq!(
                track
                    .matches("target=\"_blank\" rel=\"noopener noreferrer\"")
                    .count(),
                3
            );
            for provider in [
                "https://musicbrainz.org/recording/",
                "https://music.apple.com/song/",
                "https://www.deezer.com/track/",
            ] {
                assert!(track.contains(&format!("href=\"{provider}")));
            }
            assert!(check.html(href).await.contains("Load details"));
        }
    }
    assert!(
        album
            .page(check, &album.group, "ja-JP")
            .await
            .contains("<b dir=\"auto\">雪</b>")
    );
    for source in ["deezer", "apple"] {
        let changed = album
            .page(check, &album.group, &format!("ja-JP&track_source={source}"))
            .await;
        for expected in [
            "<b dir=\"auto\">Snow</b>".into(),
            format!("<option value=\"{source}\" selected>"),
            format!("&amp;track_source={source}#details"),
            format!("name=\"track_source\" value=\"{source}\""),
            "name=\"lang\" value=\"ja\"".into(),
        ] {
            assert!(changed.contains(&expected), "missing {expected}");
        }
        assert_eq!(
            changed
                .matches(&format!("data-title-source=\"{source}\""))
                .count(),
            3
        );
    }
    assert_eq!(check.db.sql(state).await, saved);
    assert_eq!(check.stub.paths(), calls);
}

async fn audio(check: &Check<'_>, album: &Album, html: &str, mut deezer: Value) {
    let routes = attrs(html, "data-preview=\"");
    let [first, blocked, absent] = routes.as_slice() else {
        panic!("expected three preview routes")
    };
    assert!(
        routes
            .iter()
            .all(|route| route.starts_with(&format!("/catalog/{}/preview/", album.deezer)))
    );
    let head = check.db.sql("SELECT head FROM stream").await;
    let prior = check.stub.count(DEEZER);
    deezer["tracks"]["data"][0]["preview"] = json!(SIGNED);
    deezer["tracks"]["data"][1]["preview"] =
        json!("https://cdnt-preview.dzcdn.net.other.example/api/1/audio.mp3");
    deezer["tracks"]["data"][2]["preview"] = json!(SIGNED);
    deezer["tracks"]["data"][2]["readable"] = json!(false);
    check.stub.document(DEEZER, deezer.clone());
    assert_eq!(check.get(first).await["state"], "missing");
    check.post(first, "", None, 403).await;
    check
        .post(first, "preview", Some("https://other.example"), 403)
        .await;
    check.post(first, "lookup", Some(&check.origin), 403).await;
    check
        .post(
            &first.replace(&album.deezer, &album.apple),
            "preview",
            Some(&check.origin),
            404,
        )
        .await;
    assert_eq!(check.stub.count(DEEZER), prior);
    check.simultaneous(first, "preview", 8).await;
    eventually("available audio preview", async || {
        (check.get(first).await["state"] == "ready").then_some(())
    })
    .await;
    assert_eq!(
        check.click(first, "preview").await,
        json!({"state":"ready","url":SIGNED})
    );
    for route in [blocked, absent] {
        assert_eq!(
            check.click(route, "preview").await,
            json!({"state":"missing"})
        );
    }
    assert_eq!(check.stub.count(DEEZER), prior + 1);
    assert_eq!(
        check.db.sql("SELECT count(*) FROM deezer_preview").await,
        "1"
    );
    for query in [
        "SELECT count(*) FROM source_record WHERE document::text LIKE '%synthetic-ticket%'",
        "SELECT count(*) FROM river_job WHERE args::text LIKE '%synthetic-ticket%'",
    ] {
        assert_eq!(check.db.sql(query).await, "0");
    }
    for path in [
        format!("/v1/catalog/{}", album.deezer),
        "/stats/activity".into(),
    ] {
        assert!(
            !check
                .get(&path)
                .await
                .to_string()
                .contains("synthetic-ticket")
        );
    }
    let expire = "UPDATE source_record SET fresh_until=now() WHERE kind='album_preview'";
    check.db.sql(expire).await;
    assert_eq!(check.get(first).await, json!({"state":"missing"}));
    let new = format!("{SIGNED}-new");
    deezer["tracks"]["data"][0]["preview"] = json!(new);
    check.stub.document(DEEZER, deezer.clone());
    assert_eq!(check.click(first, "preview").await["state"], "pending");
    eventually("renewed audio preview", async || {
        (check.get(first).await["url"] == new).then_some(())
    })
    .await;
    assert_eq!(check.stub.count(DEEZER), prior + 2);
    assert_eq!(check.db.sql("SELECT head FROM stream").await, head);
    check.db.sql(expire).await;
    deezer["id"] = json!(666);
    check.stub.document(DEEZER, deezer);
    assert_eq!(check.click(first, "preview").await["state"], "pending");
    eventually("wrong album rejected", async || {
        (check.get(first).await["state"] == "failed").then_some(())
    })
    .await;
    assert_eq!(
        check.click(first, "preview").await,
        json!({"state":"failed"})
    );
    assert_eq!(check.stub.count(DEEZER), prior + 3);
    assert_eq!(check.db.sql("SELECT head FROM stream").await, head);
}

fn video(id: &str, name: &str, duration: &str) -> Value {
    json!({"id":id,"snippet":{"title":name,"channelId":"c","channelTitle":"Singer"},"status":{"privacyStatus":"public","embeddable":true},"contentDetails":{"duration":duration}})
}

async fn youtube(check: &Check<'_>, album: &Album, html: &str) {
    let head = check.db.sql("SELECT head FROM stream").await;
    let paths = attrs(html, "data-youtube=\"");
    let [first, second, third] = paths.as_slice() else {
        panic!("expected three video routes")
    };
    let prior = check.stub.paths();
    for id in [&album.group, &album.singer] {
        let playlist = format!("/catalog/{id}/queue");
        check
            .post(&playlist, "youtube", Some(&check.origin), 403)
            .await;
        let tracks = check.click(&playlist, "queue").await;
        let tracks = array(&tracks["tracks"]);
        assert_eq!(
            tracks
                .iter()
                .map(|row| text(&row["youtube"]))
                .collect::<Vec<_>>(),
            paths
        );
        assert!(
            tracks
                .iter()
                .all(|row| !row["preview"].is_null() && row["artist"] == "Singer")
        );
        assert!(
            tracks
                .iter()
                .all(|row| row["artist_href"] == format!("/catalog/{}", album.singer))
        );
        assert_eq!(
            tracks
                .iter()
                .map(|row| text(&row["href"]))
                .collect::<Vec<_>>(),
            attrs(html, "data-href=\"")
        );
        let changed = check
            .click(&format!("{playlist}?track_source=deezer"), "queue")
            .await;
        let row = &changed["tracks"][0];
        assert_eq!(row["title"], "Snow");
        assert_eq!(row["youtube"], *first);
        assert_ne!(row["href"], tracks[0]["href"]);
        assert_eq!(row["artist_href"], tracks[0]["artist_href"]);
    }
    check.post(first, "", None, 403).await;
    check
        .post(first, "youtube", Some("https://other.example"), 403)
        .await;
    let key = first.rsplit_once('/').unwrap().1;
    check
        .post(
            &format!("/catalog/{}/youtube/{key}", album.apple),
            "youtube",
            Some(&check.origin),
            404,
        )
        .await;
    assert_eq!(check.get(first).await["state"], "missing");
    assert_eq!(check.stub.paths(), prior);
    let search = "/youtube/v3/search";
    let details = "/youtube/v3/videos";
    let ids = ["wrong000001", "cover000001", "match000001", "bad/id"];
    check.stub.json_route(search, move |url| {
        let q = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(q["type"], "video");
        assert_eq!(q["videoEmbeddable"], "true");
        assert_eq!(q["videoSyndicated"], "true");
        assert!(!q.contains_key("key"));
        assert!(q["q"].contains("Singer"));
        json!({"items":ids.map(|id|json!({"id":{"videoId":id}}))})
    });
    check.stub.json_route(details,move |url| {
        let q = url.query_pairs().find(|(key,_)| key=="id").unwrap().1;
        assert_eq!(q,ids[..3].join(","));
        json!({"items":[video(ids[0],"雪","PT10M"),video(ids[1],"雪 (cover)","PT3M10S"),video(ids[2],"雪","PT3M10S"),video("extra000001","雪","PT3M10S")]})
    });
    check
        .db
        .sql("UPDATE provider_budget SET allowance=1 WHERE provider='youtube'")
        .await;
    check.simultaneous(first, "youtube", 6).await;
    eventually("verified YouTube candidate", async || {
        (check.get(first).await["state"] == "ready").then_some(())
    })
    .await;
    assert_eq!(
        check.click(first, "youtube").await,
        json!({"state":"ready","video":ids[2],"channel":"Singer","title":"雪"})
    );
    let artist = check.html(&format!("/catalog/{}", album.singer)).await;
    assert!(artist.contains("data-video-id=\"match000001\""));
    assert!(
        artist.contains("data-video-title=\"雪\"")
            && !artist.contains("data-video-id=\"cover000001\"")
    );
    assert_eq!(check.click(second, "youtube").await["state"], "paused");
    assert_eq!(
        check
            .db
            .sql("SELECT used FROM provider_usage WHERE provider='youtube'")
            .await,
        "1"
    );
    assert_eq!(check.stub.count(search), 1);
    assert_eq!(check.stub.count(details), 1);
    check
        .db
        .sql("UPDATE provider_budget SET allowance=3 WHERE provider='youtube'")
        .await;
    check.stub.document(search, json!({"items":[]}));
    assert_eq!(check.click(second, "youtube").await["state"], "pending");
    eventually("YouTube miss", async || {
        (check.get(second).await["state"] == "missing").then_some(())
    })
    .await;
    assert_eq!(check.click(second, "youtube").await["state"], "missing");
    assert_eq!(check.stub.count(search), 2);
    check.stub.route(
        search,
        StatusCode::FORBIDDEN,
        json!({"error":{"errors":[{"reason":"quotaExceeded"}]}}),
        header::HeaderMap::new(),
    );
    assert_eq!(check.click(third, "youtube").await["state"], "pending");
    eventually("YouTube quota pause", async || {
        (check.get(third).await["state"] == "paused").then_some(())
    })
    .await;
    assert_eq!(check.click(first, "youtube").await["state"], "ready");
    assert_eq!(check.stub.count(search), 3);
    assert_eq!(check.db.sql("SELECT head FROM stream").await, head);
    song_pages(check, album, first).await;
}

async fn song_pages(check: &Check<'_>, album: &Album, lookup: &str) {
    let track = lookup.rsplit_once('/').unwrap().1;
    check.stub.document("/lookup",json!({"results":[{"wrapperType":"track","kind":"song","collectionId":52,"collectionName":"Sky","artistId":51,"artistName":"Singer",
        "trackId":101,"trackName":"Snow","trackTimeMillis":190100,"primaryGenreName":"Sibling genre"}]}));
    let sibling = check.fetch("recording", "apple", "101").await;
    assert_ne!(sibling, track);
    check.stub.document(
        &format!("/ws/2/recording/{}", mbid(11)),
        json!({"id":mbid(11),"title":"雪","length":190110,"isrcs":["JPAAA2400001"],
        "relations":[{"url":{"resource":"https://music.apple.com/jp/song/999"}}]}),
    );
    for refresh in [false, true] {
        if refresh {
            assert_eq!(
                check
                    .fetch("recording", "musicbrainz", &mbid(11).to_string())
                    .await,
                track
            );
        }
        let before = check.stub.paths();
        let jobs = "SELECT count(*) FROM river_job";
        let count = check.db.sql(jobs).await;
        for id in [track, &sibling] {
            let page = check.html(&format!("/catalog/{id}")).await;
            for expected in [
                format!("data-youtube=\"{lookup}\""),
                format!("data-artist-href=\"/catalog/{}\"", album.singer),
                format!("data-href=\"/catalog/{id}?from="),
                "youtube.com/watch?v=match000001".into(),
                "Sibling genre".into(),
            ] {
                assert!(page.contains(&expected), "song page missing {expected}");
            }
            let (hero, details) = page
                .split_once("<body>")
                .unwrap()
                .1
                .split_once("</article>")
                .unwrap();
            let recording = format!("musicbrainz.org/recording/{}", mbid(11));
            assert!(hero.contains("music.apple.com/song/101") && !hero.contains(&recording));
            assert!(details.contains(&recording) && hero.contains("Listen on"));
            let parent = if id == sibling {
                &album.apple
            } else {
                lookup.split('/').nth(2).unwrap()
            };
            assert!(page.contains(&format!("href=\"/catalog/{parent}\"")));
            assert!(!hero.contains("music.apple.com/jp/song/999"));
        }
        assert_eq!(check.stub.paths(), before);
        assert_eq!(check.db.sql(jobs).await, count);
    }
}

async fn public_catalog(check: &Check<'_>, album: &Album) {
    let prior = check.stub.paths();
    let server = check.service.start("serve").await;
    let api = server.api();
    let home = api
        .get("/health/live", 200)
        .await
        .url
        .origin()
        .ascii_serialization();
    let browser = |method, path: &str, host: &str, agent: &str| {
        api.request(method, path, None)
            .header(header::HOST, host)
            .header("x-forwarded-for", "203.0.113.9")
            .header(header::USER_AGENT, agent)
    };
    assert!(
        api.send(browser(Method::GET, "/", "heya.media", AGENT), 200)
            .await
            .text()
            .contains("Browse the catalogue")
    );
    api.send(
        browser(Method::GET, "/v1/search?q=singer", "heya.media", AGENT),
        401,
    )
    .await;
    let mut played = 0;
    for id in [&album.singer, &album.group] {
        let path = format!("/catalog/{id}");
        let page = api
            .send(browser(Method::GET, &path, "heya.media", AGENT), 200)
            .await;
        let html = page.text();
        if id == &album.singer {
            assert!(html.contains("data-enrich="));
            assert!(!page.headers.contains_key("x-robots-tag"));
            let hero = html
                .split_once("<article class=\"feature artist\">")
                .unwrap()
                .1
                .split_once("</article>")
                .unwrap()
                .0;
            assert!(hero.find("<h1").unwrap() < hero.find("<div class=\"info\">").unwrap());
        }
        assert!(
            page.headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .starts_with("public")
        );
        for marker in ["data-review=", "tab=json", "tab=sources"] {
            assert!(!html.contains(marker), "public page exposes {marker}");
        }
        api.send(
            browser(
                Method::GET,
                &format!("{path}?tab=json"),
                "heya.media",
                AGENT,
            ),
            400,
        )
        .await;
        // Forwarded public requests cannot perform operator-only grouping edits.
        api.send(
            browser(
                Method::POST,
                &format!("{path}/grouping"),
                home.strip_prefix("http://").unwrap(),
                AGENT,
            )
            .header(header::ORIGIN, &home)
            .header("x-heya-local", "review"),
            403,
        )
        .await;
        if let Some(queue) = attrs(html, "data-queue=\"").first() {
            played += 1;
            let queue = queue.replace("&amp;", "&");
            for (origin, agent, status) in [
                ("https://heya.media", AGENT, 200),
                ("https://elsewhere.example", AGENT, 403),
                ("https://heya.media", "Googlebot/2.1", 403),
            ] {
                api.send(
                    browser(Method::POST, &queue, "heya.media", agent)
                        .header(header::ORIGIN, origin)
                        .header("x-heya-local", "queue"),
                    status,
                )
                .await;
            }
        }
    }
    assert!(played > 0);
    assert_eq!(check.stub.paths(), prior);
    server.stop().await;
}
