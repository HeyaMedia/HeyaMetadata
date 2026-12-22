use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use reqwest::{Method, header};
use serde_json::json;
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn recommendations_keep_provider_identity() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    db.sql("UPDATE provider_gate SET interval_ms=10").await;
    let token = service.cli(&["client", "add", "recommendations"]).await;
    let [first, second, suggested, other] = std::array::from_fn(|_| Uuid::new_v4().to_string());
    for id in [&first, &second] {
        fixture.document(
            &format!("/ws/2/artist/{id}"),
            json!({"id":id,"name":format!("Seed {}", &id[..5])}),
        );
    }
    fixture.document(
        "/2.0/",
        json!({"similarartists":{"artist":[
            {"mbid":suggested,"name":"Related","match":"0.91"},
            {"name":"Related","url":"https://www.last.fm/music/Related","match":"0.5"},
        ]}}),
    );
    fixture.json_route("/similar-artists/json", move |url| {
        let (_, seed) = url
            .query_pairs()
            .find(|(key, _)| key == "artist_mbids")
            .unwrap();
        json!([
            {"reference_mbid":seed,"artist_mbid":suggested,"name":"Related","score":411},
            {"reference_mbid":seed,"artist_mbid":other,"name":"Related","score":9},
        ])
    });
    for number in [71, 72] {
        fixture.reply(
            number,
            200,
            json!({"title":format!("Movie {number}"),
            "recommendations":{"results":[{"id":73,"title":"Shared"}]},
            "similar":{"results":[{"id":73,"title":"Shared"},{"id":74,"title":"Other"}]}}),
        );
    }
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = server.api();
    let a = api
        .discover_by(&token, "artist", "musicbrainz", &first)
        .await;
    let b = api
        .discover_by(&token, "artist", "musicbrainz", &second)
        .await;
    for seed in [&a, &b] {
        let receipt = api
            .post(
                &token,
                &format!("/v1/catalog/{seed}/ensure?section=listenbrainz"),
                &json!({}),
                202,
            )
            .await;
        api.wait_ready(&token, &receipt).await;
    }
    let receipt = api
        .post(
            &token,
            &format!("/v1/catalog/{a}/ensure?section=lastfm_similar"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(&token, &receipt).await;
    let movies = [
        api.discover(&token, "movie", "71").await,
        api.discover(&token, "movie", "72").await,
    ];
    let calls = fixture.paths();
    let path = "/v1/recommendations";
    api.send(
        api.request(Method::POST, path, None)
            .header(header::CONTENT_TYPE, "application/json")
            .body(json!({"seeds":[a]}).to_string()),
        401,
    )
    .await;
    for payload in [
        json!({"seeds":[]}),
        json!({"seeds":vec![&a; 51]}),
        json!({"seeds":[a],"limit":101}),
        json!({"seeds":[a],"kinds":["bogus"]}),
    ] {
        api.post(&token, path, &payload, 400).await;
    }
    api.authenticated(
        &token,
        &format!("/v1/artists/{}/connections", movies[0]),
        404,
    )
    .await;
    api.authenticated(&token, &format!("/v1/catalog/{a}/similar?limit=0"), 400)
        .await;
    let single = api
        .authenticated(&token, &format!("/v1/catalog/{a}/similar"), 200)
        .await;
    assert_eq!(single["total"], 3, "{single}");
    let result = api
        .post(
            &token,
            path,
            &json!({"seeds":[a,b,a],"kinds":["artist"]}),
            200,
        )
        .await;
    let top = &result["items"][0];
    assert_eq!(top["provider_count"], 2);
    assert_eq!(top["seed_count"], 2);
    let because = top["because"].as_array().unwrap();
    assert_eq!(because.len(), 3);
    let mut scores = because
        .iter()
        .map(|row| row["score"].as_f64().unwrap())
        .collect::<Vec<_>>();
    scores.sort_by(f64::total_cmp);
    scores.dedup();
    assert_eq!(scores, [0.91, 411.0]);
    assert!(because.iter().all(|row| row["direction"] == "outgoing"));
    let items = result["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|row| row["id"].as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    assert!(items.last().unwrap()["id"].is_null());
    assert_ne!(
        api.post(
            &token,
            path,
            &json!({"seeds":[a,b],"exclude":[top["id"]],"limit":1}),
            200
        )
        .await["items"][0]["id"],
        top["id"]
    );
    assert_eq!(
        api.post(&token, path, &json!({"seeds":[a,b],"kinds":["anime"]}), 200)
            .await["total"],
        0
    );
    let screen = api.post(&token, path, &json!({"seeds":movies}), 200).await;
    assert_eq!(screen["total"], 2);
    assert_eq!(screen["items"][0]["provider_count"], 1);
    let relations = screen["items"][0]["because"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["relation"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(relations, BTreeSet::from(["recommendation", "similar"]));
    let graph = api
        .authenticated(&token, &format!("/v1/artists/{a}/connections"), 200)
        .await;
    let nodes = graph["nodes"].as_array().unwrap();
    assert_eq!(nodes.iter().filter(|row| row["id"] == top["id"]).count(), 1);
    assert!(nodes.iter().all(|row| row["ambiguous"] == true));
    let page = api.get(&format!("/catalog/{a}"), 200).await;
    assert!(page.text().contains("Last.fm #1") && page.text().contains("ListenBrainz #1"));
    assert_eq!(fixture.paths(), calls);
    anime(&service, &db, &fixture, &api, &token).await;
    worker.stop().await;
    server.stop().await;
}

async fn anime(service: &Service, db: &Database<'_>, fixture: &Movies, api: &Api, token: &str) {
    fixture.document(
        "/3/tv/95479",
        json!({"id":95479,"name":"JUJUTSU KAISEN","external_ids":{"tvdb_id":99},
        "recommendations":{"results":[{"id":64710,"name":"Noragami","media_type":"tv"}]}}),
    );
    let series = api.discover(token, "anime", "95479").await;
    let id = Uuid::parse_str(&series).unwrap();
    let path = format!("/v1/catalog/{series}");
    let similar_path = format!("{path}/similar");
    let requests = fixture.paths();
    for (number, (rank, score)) in [(6, 36), (12, 23), (6, 433)].into_iter().enumerate() {
        let facts = json!({"links":[{"title":"Noragami","relation":"recommendation","position":rank,"score":score,
            "target":{"kind":"anime","scheme":"anilist","value":"20447"}}]});
        db.sql(&format!("INSERT INTO imported_source(entity_id,provider,external,facts) VALUES ('{id}','anilist','cour{number}','{facts}')")).await;
    }
    service.cli(&["catalog", "rebuild", &series]).await;
    // Exact IDs collapse without the mapping file. A shared title cannot join distinct references.
    assert_eq!(
        api.authenticated(token, &similar_path, 200).await["total"],
        2
    );
    let work = tempfile::tempdir().unwrap();
    let mapping = work.path().join("anime-list-mini.json");
    fs::write(&mapping, json!([
        {"tvdb_id":99,"type":"TV","anidb_id":31,"season":{"tvdb":1}},
        {"type":"TV","anilist_id":20447,"themoviedb_id":{"tv":64710}},
        {"tvdb_id":99,"type":"MOVIE","anidb_id":32,"season":{"tvdb":0},"anilist_id":1001,"themoviedb_id":{"movie":[321]}},
        {"tvdb_id":99,"type":"SPECIAL","anidb_id":33,"season":{"tvdb":0},"anilist_id":1002},
    ]).to_string()).unwrap();
    service
        .cli(&[
            "catalog",
            "anime-lists",
            "--file",
            mapping.to_str().unwrap(),
            &series,
        ])
        .await;
    let edition = api.authenticated(token, &path, 200).await;
    assert_eq!(edition["record"]["counts"]["recommendation"], 1);
    let links = api
        .authenticated(
            token,
            &format!("{path}/links?relation=recommendation&limit=1"),
            200,
        )
        .await;
    assert!(links["next"].is_null());
    assert_eq!(links["links"].as_array().unwrap().len(), 1);
    assert_eq!(
        links["links"][0]["recommendation_sources"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let similar = api.authenticated(token, &similar_path, 200).await;
    assert_eq!(
        similar,
        api.post(
            token,
            "/v1/recommendations",
            &json!({"seeds":[series],"kinds":["anime"]}),
            200
        )
        .await
    );
    assert_eq!(similar["total"], 1);
    let item = &similar["items"][0];
    assert_eq!(item["title"], "Noragami");
    assert_eq!(item["provider_count"], 2);
    let evidence = item["because"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["provider"].as_str().unwrap(),
                row["rank"].as_u64().unwrap(),
                row["target"]["value"].as_str().unwrap(),
                row["score"].as_f64().map(f64::to_bits),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        evidence,
        BTreeSet::from([
            ("tmdb", 1, "64710", None),
            ("anilist", 6, "20447", Some(433.0_f64.to_bits()))
        ])
    );
    let page = api.get(&format!("/catalog/{series}"), 200).await;
    assert_eq!(page.text().matches("<b>Noragami</b>").count(), 1);
    assert!(page.text().contains("AniList #6") && page.text().contains("TMDB #1"));
    service.cli(&["catalog", "rebuild", &series]).await;
    assert_eq!(edition, api.authenticated(token, &path, 200).await);

    // Sharing a TVDB series with the seed must preserve the film and special.
    let links = [("Film", "1001"), ("Special", "1002")].map(|(name, key)| {
        json!({"title":name,"relation":"recommendation","target":{"kind":"anime","scheme":"anilist","value":key}})
    });
    let facts = json!({"links":links});
    db.sql(&format!("INSERT INTO imported_source(entity_id,provider,external,facts) VALUES ('{id}','anilist','related','{facts}')")).await;
    service.cli(&["catalog", "rebuild", &series]).await;
    let similar = api.authenticated(token, &similar_path, 200).await;
    let by_title = similar["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["title"].as_str().unwrap(), &item["target"]))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(by_title.len(), 3);
    assert_eq!(
        by_title["Film"],
        &json!({"kind":"movie","scheme":"tmdb","value":"321"})
    );
    assert_eq!(
        by_title["Special"],
        &json!({"kind":"anime","scheme":"anilist","value":"1002"})
    );
    assert_eq!(fixture.paths(), requests);
}
