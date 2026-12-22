use axum::{Json, response::IntoResponse};
use reqwest::{Method, StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service, eventually};

struct Check<'a> {
    service: &'a Service,
    stub: &'a Movies,
    db: &'a Database<'a>,
    api: Api,
    token: String,
}

impl Check<'_> {
    async fn get(&self, path: &str) -> Value {
        self.api.authenticated(&self.token, path, 200).await
    }

    async fn post(&self, path: &str, body: Value, status: u16) -> Value {
        self.api.post(&self.token, path, &body, status).await
    }

    async fn fetch(&self, kind: &str, scheme: &str, id: &str) -> String {
        self.api.discover_by(&self.token, kind, scheme, id).await
    }

    async fn wait(&self, path: &str, state: &str) -> Value {
        eventually(state, async || {
            let row = self.get(path).await;
            match row["state"].as_str().unwrap() {
                "pending" | "queued" | "running" => None,
                status => {
                    assert_eq!(status, state, "{row}");
                    Some(row)
                }
            }
        })
        .await
    }

    async fn ensure(&self, path: &str, state: &str) -> Value {
        let pending = self.post(path, json!({}), 202).await;
        assert_eq!(pending["state"], "pending");
        self.wait(
            &format!("/v1/requests/{}", pending["request_id"].as_str().unwrap()),
            state,
        )
        .await
    }

    async fn hero(&self, id: &str, query: &str, lang: &str) -> String {
        let reply = self
            .api
            .send(
                self.api
                    .request(Method::GET, &format!("/catalog/{id}{query}"), None)
                    .header(header::ACCEPT_LANGUAGE, lang),
                200,
            )
            .await;
        let (_, body) = reply.text().split_once("<body>").unwrap();
        body.split_once("</article>").unwrap().0.to_owned()
    }

    async fn page(&self, id: &str, query: &str) -> String {
        self.api
            .get(&format!("/catalog/{id}{query}"), 200)
            .await
            .text()
            .to_owned()
    }
}

fn provider(id: u32, name: &str, rank: u32, logo: &str) -> Value {
    json!({"provider_id":id,"provider_name":name,"display_priority":rank,"logo_path":logo})
}

fn video(key: &str, name: &str, role: &str, site: &str) -> Value {
    json!({"site":site,"key":key,"type":role,"name":name})
}

fn trailer(key: &str) -> Value {
    video(key, "Trailer", "Trailer", "YouTube")
}

fn assert_watch_request(url: &reqwest::Url) {
    let append = url
        .query_pairs()
        .find(|(name, _)| name == "append_to_response")
        .unwrap()
        .1;
    assert!(
        append
            .split(',')
            .any(|section| section == "watch/providers")
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn regional_offers_trailers_and_verified_schedules() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let cache = tempfile::tempdir().unwrap();
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone()),
        (
            "HEYA_METADATA_DATA_DIR",
            cache.path().to_str().unwrap().into(),
        ),
    ]);
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "availability"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let check = Check {
        service: &service,
        stub: &stub,
        db: &db,
        api: running.api(),
        token,
    };
    movie(&check).await;
    series(&check).await;
    schedules(&check).await;
    worker.stop().await;
    running.stop().await;
}

async fn movie(check: &Check<'_>) {
    let url = "https://www.themoviedb.org/movie/77-flower/watch?locale=";
    let first = provider(10, "First", 1, "/logo.png");
    let second = provider(5, "Second", 10, "/logo.png");
    let dk = json!({"link":format!("{url}DK"),"flatrate":[second,first,first],"rent":[first],"free":[provider(7,"Library",3,"/../bad")],"ads":[provider(9,"Adverts",2,"/logo.png")]});
    let us = json!({"link":format!("{url}US"),"buy":[provider(3,"Store",1,"/logo.png")]});
    let mut regions = json!({"DK":dk,"US":us});
    for (region, link) in [
        (
            "GB",
            "https://invalid.example/movie/77/watch?locale=GB".into(),
        ),
        ("ES", format!("{url}US")),
        ("DE", format!("{}DE", url.replace("77-", "78-"))),
        (
            "CA",
            "https://www.themoviedb.org/tv/77/watch?locale=CA".into(),
        ),
    ] {
        let mut offer = dk.clone();
        offer["link"] = json!(link);
        regions[region] = offer;
    }
    let mut data = json!({"id":77,"title":"Flower","watch/providers":{"results":regions},"videos":{"results":[
        video("teaser12345","Official teaser","Teaser","YouTube"),
        video("wrongsite12","Official trailer","Trailer","Vimeo"),
        video("bad-key!","Official trailer","Trailer","YouTube"),
        trailer("trailer1234"),video("official_77","Official trailer","Trailer","YouTube")
    ]}});
    let full = data.clone();
    check.stub.json_route("/3/movie/77", move |url| {
        assert_watch_request(url);
        full.clone()
    });
    let lookup = check.post("/v1/lookups",json!({"key":Uuid::new_v4(),"evidence":{"kind":"movie","ids":{"tmdb":"77"}},"sections":["watch"]}),202).await;
    let result = check
        .wait(
            &format!("/v1/lookups/{}", lookup["request_id"].as_str().unwrap()),
            "ready",
        )
        .await;
    let id = result["entity_id"].as_str().unwrap();
    eventually("no separate watch job", async || {
        (check.db.sql("SELECT count(*) FROM lookup_extra").await == "0").then_some(())
    })
    .await;
    let path = format!("/v1/catalog/{id}");
    let record = check
        .api
        .send(
            check.api.request(Method::GET, &path, Some(&check.token)),
            200,
        )
        .await;
    let watch = record.json()["record"]["watch"].take();
    assert_eq!(watch["attribution"], "JustWatch");
    assert_eq!(
        watch["regions"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["DK", "US"]
    );
    assert_eq!(
        watch["regions"]["DK"],
        json!({"url":format!("{url}DK"),"offers":{"stream":["10","5"],"free":["7"],"ads":["9"],"rent":["10"]}})
    );
    assert_eq!(watch["providers"]["10"]["logo_path"], "/logo.png");
    assert!(watch["providers"]["7"]["logo_path"].is_null());
    assert_eq!(
        check.get("/v1/movies/tmdb/77").await["movie"]["title"],
        "Flower"
    );
    let ensure = format!("{path}/ensure");
    assert_eq!(
        check
            .post(
                &format!("{ensure}?section=watch&language=ja-JP"),
                json!({}),
                200
            )
            .await["state"],
        "resolved"
    );
    let jobs = "SELECT count(*) FROM river_job";
    let before = check.db.sql(jobs).await;
    let body = check.hero(id, "?language=ja-JP", "en-GB,en-DK,da-DK").await;
    assert!(body.contains(&format!("{url}DK")) && !body.contains("locale=US"));
    assert!(!body.contains("JustWatch") && !body.contains("class=\"via\""));
    for expected in [
        "title=\"First · Stream · DK\"",
        "aria-label=\"First, Stream, DK\"",
        "src=\"/images/v1/",
        "data-video-id=\"official_77\"",
    ] {
        assert!(body.contains(expected), "missing {expected}");
    }
    let page = check.page(id, "").await;
    assert!(
        page.split_once("<footer class=\"wrap\">")
            .unwrap()
            .1
            .contains("href=\"https://www.justwatch.com/\">JustWatch</a>")
    );
    assert_eq!(body.matches("class=\"offer\"").count(), 4);
    assert!(body.find("First · Stream").unwrap() < body.find("Second · Stream").unwrap());
    assert!(
        check
            .hero(id, "?region=se", "en-DK")
            .await
            .contains("title=\"Store · Buy · US\"")
    );
    assert!(
        check
            .hero(id, "?region=us", "en-DK")
            .await
            .contains(&format!("{url}US"))
    );
    assert!(
        check
            .hero(id, "?region=bad", "en-DK")
            .await
            .contains(&format!("{url}DK"))
    );
    check.service.cli(&["catalog", "rebuild", id]).await;
    check
        .api
        .send(
            check
                .api
                .request(Method::GET, &path, Some(&check.token))
                .header(header::IF_NONE_MATCH, record.headers[header::ETAG].clone()),
            304,
        )
        .await;
    assert_eq!(check.db.sql(jobs).await, before);
    assert_eq!(
        check.stub.paths(),
        std::collections::HashMap::from([("/3/movie/77".to_owned(), 1)])
    );
    data.as_object_mut().unwrap().remove("watch/providers");
    check.stub.document("/3/movie/77", data);
    check
        .db
        .sql("UPDATE source_record SET fresh_until=now() WHERE external='77'")
        .await;
    check.ensure(&ensure, "failed").await;
    assert_eq!(check.get(&path).await["record"]["watch"], watch);
}

async fn series(check: &Check<'_>) {
    let source = "/3/tv/50";
    let url = "https://www.themoviedb.org/tv/50/watch?locale=DK";
    let watch_path = format!("{source}/watch/providers");
    let offer = json!({"link":url,"flatrate":[provider(1,"TV service",1,"/logo.png")]});
    let mut data = json!({"id":50,"name":"Show","videos":{"results":[trailer("show_123456")]},"seasons":[{"season_number":1,"name":"First season"}]});
    check.stub.document(source, data.clone());
    let tv = check.fetch("tv", "tmdb", "50").await;
    let path = format!("/v1/catalog/{tv}");
    let ensure = format!("{path}/ensure");
    let watch = format!("{ensure}?section=watch");
    let initial = check.get(&path).await;
    assert!(initial["record"].get("watch").is_none());
    check
        .stub
        .document(&watch_path, json!({"id":50,"results":{"DK":offer}}));
    check.ensure(&watch, "ready").await;
    let saved = check.get(&path).await;
    assert_eq!(
        saved["revision"].as_u64().unwrap(),
        initial["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(saved["record"]["counts"], initial["record"]["counts"]);
    assert_eq!(
        check.post(&watch, json!({}), 200).await["state"],
        "resolved"
    );
    data["watch/providers"] = json!({"results":{}});
    data["videos"] = json!({"results":[trailer("anime_12345")]});
    check.stub.document(source, data.clone());
    let anime = check.fetch("anime", "tmdb", "50").await;
    assert_eq!(
        check
            .post(
                &format!("/v1/catalog/{anime}/ensure?section=watch"),
                json!({}),
                200
            )
            .await["state"],
        "resolved"
    );
    check.stub.document(
        &format!("{source}/season/1"),
        json!({"id":100,"name":"Season 1","season_number":1}),
    );
    check.stub.document(&format!("{source}/season/1/episode/1"),json!({"id":101,"name":"Pilot","season_number":1,"episode_number":1,"show_id":50,"videos":{"results":[trailer("ep1_1234567")]}}));
    let season = check.fetch("season", "tmdb_order", "50/1").await;
    let episode = check.fetch("episode", "tmdb_order", "50/1/1").await;
    let anime_season = check.fetch("anime_season", "tmdb_order", "50/1").await;
    for (id, trailer) in [
        (&tv, "show_123456"),
        (&season, "show_123456"),
        (&episode, "ep1_1234567"),
    ] {
        let body = check.hero(id, "", "en-DK").await;
        assert!(body.contains(url) && body.contains(&format!("data-video-id=\"{trailer}\"")));
    }
    for id in [&anime, &anime_season] {
        let body = check.hero(id, "", "en-DK").await;
        assert!(!body.contains("class=\"elsewhere watch\""));
        assert!(body.contains("data-video-id=\"anime_12345\""));
    }
    assert_eq!(check.stub.count(&watch_path), 1);
    check
        .db
        .sql("UPDATE source_record SET fresh_until=now() WHERE external='50/watch/providers'")
        .await;
    check
        .stub
        .document(&watch_path, json!({"id":51,"results":{}}));
    check.ensure(&watch, "failed").await;
    assert!(check.hero(&episode, "", "en-DK").await.contains(url));
    data["videos"] = json!({"results":[trailer("show_123456")]});
    check.stub.document(source, data);
    check
        .db
        .sql("UPDATE source_record SET fresh_until=now() WHERE kind='tv' AND external='50'")
        .await;
    check.ensure(&ensure, "ready").await;
    assert_eq!(
        check.get(&path).await["record"]["watch"]["regions"],
        json!({})
    );
    assert!(
        !check
            .hero(&episode, "", "en-DK")
            .await
            .contains("class=\"elsewhere watch\"")
    );
}

async fn schedules(check: &Check<'_>) {
    const HOME: &str = "https://www.netflix.com/title/71000001";
    const TMDB: &str = "https://www.themoviedb.org/tv/71-the-show/watch?locale=";
    let netflix = provider(8, "Netflix", 1, "/logo.png");
    check.stub.document("/3/tv/71",json!({"id":71,"name":"Primary","homepage":"https://example.org/studio","external_ids":{"tvdb_id":710,"imdb_id":"tt1111777"},
        "watch/providers":{"results":{"DK":{"link":format!("{TMDB}DK"),"flatrate":[netflix,provider(350,"Apple TV",3,"/logo.png")]},"US":{"link":format!("{TMDB}US"),"rent":[netflix]}}}}));
    let tv = check.fetch("tv", "tmdb", "71").await;
    let path = format!("/v1/catalog/{tv}");
    let before = check
        .api
        .send(
            check.api.request(Method::GET, &path, Some(&check.token)),
            200,
        )
        .await;
    assert!(!check.hero(&tv, "", "en-DK").await.contains(HOME));
    check.stub.request_route("/lookup/shows", |parts, _| {
        assert_eq!(parts.method, Method::GET);
        assert!(!parts.headers.contains_key(header::AUTHORIZATION));
        assert_eq!(parts.uri.query(), Some("thetvdb=710"));
        (
            StatusCode::MOVED_PERMANENTLY,
            [(header::LOCATION, "https://api.tvmaze.com/shows/712")],
            Json(json!({})),
        )
            .into_response()
    });
    check.stub.json_route("/shows/712",|url| {
        let mut embed = url.query_pairs().filter_map(|(name,value)| (name == "embed[]").then_some(value)).collect::<Vec<_>>();
        embed.sort();
        assert_eq!(embed,["cast","nextepisode","previousepisode"]);
        json!({"id":712,"name":"Secondary","officialSite":HOME,"externals":{"thetvdb":710,"imdb":"tt1111777"},
            "webChannel":{"name":"Netflix","country":{"code":"DK","timezone":"Europe/Copenhagen"}},"schedule":{"days":["Friday"],"time":"20:00"},
            "_embedded":{"cast":[{"person":{"name":"Actor","id":200}}],"nextepisode":{"name":"Tomorrow","season":1,"number":2,"airdate":"2027-01-08","airstamp":"2027-01-08T19:00:00+00:00"},
            "previousepisode":{"season":1,"number":1,"airdate":"2027-01-01"}}})
    });
    let route = format!("{path}/ensure?section=tvmaze");
    let receipt = check.ensure(&route, "ready").await;
    assert_eq!(receipt["attempts"], 2);
    assert_eq!(receipt["entity_id"], tv);
    let current = check
        .api
        .send(
            check
                .api
                .request(Method::GET, &path, Some(&check.token))
                .header(header::IF_NONE_MATCH, before.headers[header::ETAG].clone()),
            200,
        )
        .await
        .json();
    let record = &current["record"];
    assert_eq!(
        current["revision"].as_u64().unwrap(),
        before.json()["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(record["title"], "Primary");
    assert_eq!(record["ids"]["tvmaze"], "712");
    assert_eq!(record["evidence"]["broadcast"]["source"], "tvmaze");
    assert_eq!(
        record["detail"]["data"]["homepage"],
        "https://example.org/studio"
    );
    let broadcast = &record["detail"]["data"]["broadcast"];
    assert_eq!(broadcast["web_channel"], "Netflix");
    assert_eq!(broadcast["country"], "DK");
    assert_eq!(broadcast["days"], json!(["Friday"]));
    assert_eq!(broadcast["next"]["airstamp"], "2027-01-08T19:00:00+00:00");
    assert_eq!(broadcast["previous"]["number"], 1);
    assert_eq!(record["watch"]["providers"]["8"]["title_url"], HOME);
    assert!(
        record["watch"]["providers"]["350"]
            .get("title_url")
            .is_none()
    );
    assert_eq!(
        check
            .post(&format!("{route}&language=fr"), json!({}), 200)
            .await["state"],
        "resolved"
    );
    assert_eq!(check.stub.count("/lookup/shows"), 1);
    assert_eq!(check.stub.count("/shows/712"), 1);
    let default = check.hero(&tv, "", "en-DK").await;
    assert!(default.contains(HOME) && default.contains(&format!("{TMDB}DK")));
    let us = check.hero(&tv, "?region=US", "en-DK").await;
    assert!(!us.contains(HOME) && us.contains(&format!("{TMDB}US")));
    let page = check.page(&tv, "").await;
    for expected in [
        "Friday · 20:00",
        "Copenhagen time",
        "S01 E02 · 2027-01-08",
        "www.tvmaze.com/shows/712",
        "CC BY-SA 4.0",
    ] {
        assert!(page.contains(expected), "missing {expected}");
    }
    assert!(
        check
            .page(&tv, "?region=dk")
            .await
            .contains("&amp;region=DK#details")
    );
    check.service.cli(&["catalog", "rebuild", &tv]).await;
    assert_eq!(check.get(&path).await["revision"], current["revision"]);
    season_offers(check, &tv, HOME, TMDB, netflix).await;
    mismatches(check).await;
}

async fn season_offers(
    check: &Check<'_>,
    tv: &str,
    home: &str,
    tmdb: &'static str,
    netflix: Value,
) {
    let source = "/3/tv/71/season/1";
    let separate = format!("{source}/watch/providers");
    check.stub.json_route(source,move |url| {
        assert_watch_request(url);
        json!({"id":713,"name":"One","season_number":1,"watch/providers":{"results":{"DK":{"link":format!("{tmdb}DK"),"flatrate":[netflix]}}}})
    });
    check.stub.document(
        &format!("{source}/episode/1"),
        json!({"id":714,"name":"Episode one","season_number":1,"episode_number":1}),
    );
    let season = check.fetch("season", "tmdb_order", "71/1").await;
    let episode = check.fetch("episode", "tmdb_order", "71/1/1").await;
    let route = format!("/v1/catalog/{season}/ensure?section=watch");
    assert_eq!(
        check.post(&route, json!({}), 200).await["state"],
        "resolved"
    );
    for id in [&season, &episode] {
        let hero = check.hero(id, "", "en-DK").await;
        assert!(hero.contains(home) && !hero.contains("Apple TV"));
        assert!(
            !check
                .hero(id, "?region=US", "en-DK")
                .await
                .contains("class=\"elsewhere watch\"")
        );
    }
    assert_eq!(check.stub.count(&separate), 0);
    check
        .db
        .sql("UPDATE source_record SET fresh_until=now() WHERE kind='season' AND external='71/1'")
        .await;
    check.stub.document(&separate,json!({"id":713,"results":{"DK":{"link":format!("{tmdb}DK"),"free":[provider(66,"Season only",1,"/logo.png")]}}}));
    check.ensure(&route, "ready").await;
    let updated = check.hero(&episode, "", "en-DK").await;
    assert!(updated.contains("Season only") && !updated.contains(home));
    check
        .db
        .sql("UPDATE source_record SET fresh_until=now() WHERE kind='season'")
        .await;
    check
        .stub
        .document(&separate, json!({"id":71,"results":{}}));
    check.ensure(&route, "failed").await;
    assert!(
        check
            .hero(&episode, "", "en-DK")
            .await
            .contains("Season only")
    );
    assert!(check.hero(tv, "", "en-DK").await.contains(home));
}

async fn mismatches(check: &Check<'_>) {
    for (id, location, attempts) in [
        (72, "https://unrelated.example/shows/716", 1),
        (73, "/shows/716", 2),
    ] {
        check.stub.document(
            &format!("/3/tv/{id}"),
            json!({"id":id,"name":"Other","external_ids":{"imdb_id":format!("tt11111{id}")}}),
        );
        check.stub.request_route("/lookup/shows", move |parts, _| {
            assert_eq!(parts.method, Method::GET);
            assert!(!parts.headers.contains_key(header::AUTHORIZATION));
            (
                StatusCode::MOVED_PERMANENTLY,
                [(header::LOCATION, location)],
                Json(json!({})),
            )
                .into_response()
        });
        check.stub.document(
            "/shows/716",
            json!({"id":716,"name":"Other","externals":{"imdb":"tt0000001"}}),
        );
        let anime = check.fetch("anime", "tmdb", &id.to_string()).await;
        let path = format!("/v1/catalog/{anime}");
        let result = check
            .ensure(&format!("{path}/ensure?section=tvmaze"), "failed")
            .await;
        assert_eq!(result["attempts"], attempts);
        assert!(
            check.get(&path).await["record"]["ids"]
                .get("tvmaze")
                .is_none()
        );
    }
    assert_eq!(check.stub.count("/shows/716"), 1);
}
