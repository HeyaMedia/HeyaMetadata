use reqwest::{Method, StatusCode, header};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Postgres, Reply, Service, eventually};

fn intent(kind: &str, tmdb: &str, sections: &[&str]) -> Value {
    json!({"key": Uuid::new_v4(), "evidence": {"kind":kind,"ids": { (if kind == "artist" { "deezer" } else { "tmdb" }): tmdb}}, "sections": sections})
}

async fn visitor(api: &Api, path: &str) -> Reply {
    api.send(
        api.request(Method::GET, path, None)
            .header(header::HOST, "heya.media")
            .header("x-forwarded-for", "203.0.113.8")
            .header(header::USER_AGENT, "Mozilla/5.0"),
        200,
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn verified_enrichment() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    db.sql("UPDATE provider_gate SET interval_ms=10").await;
    let token = service.cli(&["client", "add", "enrichment"]).await;

    for (path, body) in [
        (
            "/3/tv/12",
            json!({"id": 12, "name": "First", "external_ids": {"imdb_id": "tt1111111"},
            "recommendations": {"results": [{"id": 45, "name": "Neighbor", "media_type": "tv"}]}}),
        ),
        (
            "/shows/712",
            json!({"id": 712, "name": "First", "externals": {"thetvdb": 99, "imdb": "tt1111111"}}),
        ),
        (
            "/v3.2/tv/99",
            json!({"thetvdb_id": "99", "tvposter": [{"url": "https://assets.fanart.tv/fanart/poster.jpg"}]}),
        ),
        (
            "/omdb",
            json!({"Response": "True", "Type": "series", "imdbID": "tt1111111",
            "Ratings": [{"Source": "Internet Movie Database", "Value": "8.3/10"}]}),
        ),
        (
            "/3/movie/77",
            json!({"id": 77, "title": "Already here", "imdb_id": "tt2222222"}),
        ),
        (
            "/3/tv/13",
            json!({"id": 13, "name": "Second", "external_ids": {"tvdb_id": 98}}),
        ),
        (
            "/3/tv/14",
            json!({"id": 14, "name": "Third", "external_ids": {"tvdb_id": 97}}),
        ),
        (
            "/anime-list-mini.json",
            json!([
                {"tvdb_id": 98, "anidb_id": 31, "kitsu_id": 790, "season": {"tvdb": 1}},
                {"tvdb_id": 97, "anidb_id": 32, "kitsu_id": 791, "season": {"tvdb": 2}},
                {"tvdb_id": 97, "anidb_id": 33, "kitsu_id": 791, "season": {"tvdb": 0}},
                {"tvdb_id": 99, "anidb_id": 34, "kitsu_id": 792, "season": {"tvdb": 1}},
            ]),
        ),
        (
            "/api/edge/anime/790",
            json!({"data": {"type": "anime", "id": "790", "attributes": {"canonicalTitle": "A verified cour"}}}),
        ),
    ] {
        fixture.document(path, body);
    }
    let mut redirect = header::HeaderMap::new();
    redirect.insert(
        header::LOCATION,
        "https://api.tvmaze.com/shows/712".parse().unwrap(),
    );
    fixture.route(
        "/lookup/shows",
        StatusCode::MOVED_PERMANENTLY,
        json!({}),
        redirect,
    );
    let server = service.start("serve").await;
    let api = server.api();
    let worker = service.start("worker").await;
    let movie = api.discover(&token, "movie", "77").await;
    worker.stop().await;

    let providers = "omdb,tvmaze,fanart,anime_lists,kitsu,thexem";
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", providers.into());
    let worker = service.start("worker").await;
    let lookup = api
        .post(&token, "/v1/lookups", &intent("tv", "12", &[]), 202)
        .await;
    let lookup_path = format!("/v1/lookups/{}", lookup["request_id"].as_str().unwrap());
    let uid = eventually("series lookup", async || {
        let row = api.authenticated(&token, &lookup_path, 200).await;
        if row["state"] == "pending" {
            return None;
        }
        assert_eq!(row["state"], "ready", "{row}");
        Some(row["entity_id"].as_str().unwrap().to_owned())
    })
    .await;
    let path = format!("/catalog/{uid}");
    let record_path = format!("/v1{path}");
    let enrichment_path = format!("{path}/enrichment");
    let movie_enrichment = format!("/catalog/{movie}/enrichment");
    eventually("fanart after cold publication", async || {
        (fixture.count("/v3.2/tv/99") == 1).then_some(())
    })
    .await;
    wait_enrichment(&api, &token, &enrichment_path).await;
    let record = api.authenticated(&token, &record_path, 200).await["record"].take();
    assert_eq!(record["ids"]["tvdb"], "99");
    assert_eq!(record["ids"]["tvmaze"], "712");
    assert!(
        record["ratings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["source"] == "omdb" && r["value"] == 8.3)
    );
    assert!(
        record["artwork"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["source"] == "fanart")
    );
    assert_eq!(fixture.count("/map/all"), 1);
    assert_eq!(fixture.count("/3/tv/45"), 0);
    assert_eq!(fixture.count("/lookup/shows"), 1);
    assert_eq!(fixture.count("/shows/712"), 1);
    assert_eq!(fixture.count("/v4/series/99/extended"), 0);
    assert_eq!(
        api.authenticated(&token, &movie_enrichment, 200).await["pending"],
        false
    );
    assert_eq!(
        service.json(&["catalog", "enrich", &movie]).await,
        json!({"checked": 1, "queued": 2})
    );
    wait_enrichment(&api, &token, &movie_enrichment).await;
    assert_eq!(
        db.sql("SELECT state FROM source_record WHERE kind='movie' AND provider='omdb'")
            .await,
        "failed"
    );
    for id in ["13", "14"] {
        api.discover(&token, "anime", id).await;
    }
    eventually("verified Kitsu lookup", async || {
        (fixture.count("/api/edge/anime/790") == 1).then_some(())
    })
    .await;
    eventually("enrichment completes", async || {
        (db.sql("SELECT count(*) FROM lookup_extra").await == "0").then_some(())
    })
    .await;
    assert_eq!(fixture.count("/anime-list-mini.json"), 1);
    assert_eq!(fixture.count("/api/edge/anime/791"), 0);
    assert_eq!(fixture.count("/api/edge/anime/792"), 0);
    assert_eq!(
        db.sql("SELECT external FROM source_record WHERE provider='kitsu' AND state='ready'")
            .await,
        "98/31/790"
    );
    worker.stop().await;

    // New credentials can make a saved title eligible. Many page reads create one plan.
    db.sql("UPDATE provider_gate SET automatic=true WHERE provider='tvdb'")
        .await;
    let mut readers = JoinSet::new();
    for _ in 0..8 {
        let (api, token, path) = (api.clone(), token.clone(), record_path.clone());
        readers.spawn(async move { api.authenticated(&token, &path, 200).await });
        if readers.len() == 4 {
            readers.join_next().await.unwrap().unwrap();
        }
    }
    while let Some(result) = readers.join_next().await {
        result.unwrap();
    }
    assert_eq!(db.sql("SELECT section FROM lookup_extra").await, "tvdb");
    let page = visitor(&api, &format!("{path}?tab=artwork")).await;
    assert!(page.text().contains("data-enrich="));
    assert!(
        page.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("no-store")
    );
    assert_eq!(
        api.authenticated(&token, &format!("{enrichment_path}?lang=en-US"), 200)
            .await["pending"],
        true
    );
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", format!("{providers},tvdb"));
    let worker = service.start("worker").await;
    wait_enrichment(&api, &token, &enrichment_path).await;
    assert!(
        visitor(&api, &path).await.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .starts_with("public")
    );
    let calls = fixture.paths();
    assert_eq!(
        service.json(&["catalog", "enrich", &uid]).await["queued"],
        0
    );
    assert_eq!(
        service.json(&["catalog", "enrich", &movie]).await["queued"],
        0
    );
    assert_eq!(db.sql("SELECT count(*) FROM lookup_extra").await, "0");
    assert_eq!(fixture.paths(), calls);
    worker.stop().await;

    db.sql(
        "INSERT INTO lookup_extra(entity_id,language,section,client_id)
        SELECT (SELECT entity_id FROM projection LIMIT 1),'en-US','queued-'||i,
               (SELECT id FROM api_client WHERE name='heya-catalogue')
        FROM generate_series(1,501) i",
    )
    .await;
    db.sql("INSERT INTO provider_gate(provider,automatic,interval_ms,slots) VALUES('trakt',true,1100,1)").await;
    assert_eq!(
        service.json(&["catalog", "enrich", &uid]).await["queued"],
        1
    );
    assert_eq!(
        service.json(&["catalog", "enrich", &uid]).await["queued"],
        0
    );
    let sections = [
        "detail",
        "musicbrainz",
        "apple",
        "deezer",
        "lastfm",
        "artwork",
        "top_tracks",
        "similar",
        "discography",
        "listenbrainz",
        "wikidata",
    ];
    api.post(
        &token,
        "/v1/lookups",
        &intent("artist", "123", &sections),
        202,
    )
    .await;
    api.post(
        &token,
        "/v1/lookups",
        &intent("artist", "123", &["made_up"]),
        400,
    )
    .await;
    server.stop().await;
}

async fn wait_enrichment(api: &Api, token: &str, path: &str) {
    eventually("the enrichment plan finishes", async || {
        (api.authenticated(token, path, 200).await["pending"] == false).then_some(())
    })
    .await;
}
