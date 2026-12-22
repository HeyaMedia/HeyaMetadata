use std::collections::BTreeSet;
use std::path::PathBuf;

use reqwest::{Method, header};
use serde_json::{Value, json};

use super::audio::mbid;
use super::{Check, Postgres, Reply, Service, eventually, rows, text};

const STATE: &str = "SELECT head,(SELECT count(*) FROM river_job) FROM stream";
const LOOKUP: &str = "/lookup";

async fn identity(check: &Check<'_>, kind: &str, scheme: &str, value: &str) -> String {
    check
        .post(
            "/v1/discoveries",
            &json!({"kind":kind,"ids":{scheme:value}}),
            200,
        )
        .await["entity_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn html(check: &Check<'_>, path: &str) -> String {
    let reply = check.api.get(path, 200).await;
    assert_eq!(reply.headers[header::CACHE_CONTROL], "private, no-store");
    reply.text().to_owned()
}

async fn detail(check: &Check<'_>, entity: &str) -> String {
    html(check, &format!("/catalog/{entity}")).await
}

fn linked(doc: &str, id: &str) -> bool {
    doc.contains(&format!("href=\"/catalog/{id}\""))
        || doc.contains(&format!("href=\"/catalog/{id}?from="))
}

async fn origin(check: &Check<'_>) -> String {
    check
        .api
        .get("/health/live", 200)
        .await
        .url
        .origin()
        .ascii_serialization()
}

async fn local_post(
    check: &Check<'_>,
    path: &str,
    origin: Option<&str>,
    action: Option<&str>,
    body: &Value,
    status: u16,
) -> Reply {
    let mut request = check.api.request(Method::POST, path, None);
    if !body.is_null() {
        request = request
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    if let Some(action) = action {
        request = request.header("X-Heya-Local", action);
    }
    check.api.send(request, status).await
}

pub(super) async fn catalogue_layers(
    pg: &Postgres,
    check: &Check<'_>,
    movie: &str,
    artist: &str,
    track: &str,
) {
    let anime = super::video::episodic(check).await;
    super::video::anime_orders(check, &anime).await;
    let tv = identity(check, "tv", "tmdb", "1200").await;
    let season = identity(check, "season", "tmdb_order", "1200/0").await;
    let episode = identity(check, "episode", "tmdb_order", "1200/0/1").await;
    let anime_season = check
        .fetch("anime_season", json!({"tmdb_order":"1200/0"}))
        .await;
    let anime_episode = check
        .fetch("anime_episode", json!({"tmdb_order":"1200/0/1"}))
        .await;
    let album = identity(check, "release_group", "musicbrainz", &mbid(3)).await;
    let release = identity(check, "release", "musicbrainz", &mbid(4)).await;
    let remaster = identity(check, "release", "musicbrainz", &mbid(5)).await;
    let work = identity(check, "work", "musicbrainz", &mbid(8)).await;
    let before = check.stub.paths();
    let endpoint = format!("/v1/catalog/{artist}/discography");
    if let Some(binary) = std::env::var_os("HEYA_TEST_BACKEND") {
        let db = pg.database("backend").await;
        let binary = PathBuf::from(binary)
            .canonicalize()
            .expect("HEYA_TEST_BACKEND binary");
        let mut backend = Service::new(binary, "HEYA_DATABASE_URL", db.url());
        backend.settings.extend([
            ("HEYA_METADATA_URL", origin(check).await),
            ("HEYA_METADATA_TOKEN", check.token.clone()),
        ]);
        assert_eq!(
            backend_metadata(&backend, &check.token, &["anime-titles", "探検"]).await[0]["series"],
            json!([anime])
        );
        for (command, path) in [
            (
                vec!["recording-matches", track],
                format!("/v1/catalog/{track}/recordings"),
            ),
            (vec!["discography", artist], endpoint.clone()),
            (vec!["get", artist], format!("/v1/catalog/{artist}")),
            (
                vec!["sources", artist],
                format!("/v1/catalog/{artist}/sources"),
            ),
            (
                vec!["links", artist, "--relation", "store_release"],
                format!("/v1/catalog/{artist}/links?relation=store_release"),
            ),
            (
                vec!["search", "Ado", "--kind", "artist"],
                "/v1/search?q=Ado&kind=artist".to_owned(),
            ),
        ] {
            assert_eq!(
                backend_metadata(&backend, &check.token, &command).await,
                check.get(&path).await
            );
        }
    }
    let checkpoint = check.db.sql(STATE).await;
    let top = html(check, "/catalog").await;
    let people = detail(check, &format!("{movie}?tab=artwork")).await;
    for value in [
        "Cast portraits",
        "Keanu Reeves",
        "/original/8RZLOyYGsoRe9p44q3xin9QkMHv.jpg",
    ] {
        assert!(people.contains(value), "{value}");
    }
    assert!(
        detail(check, movie)
            .await
            .contains("/w185/8RZLOyYGsoRe9p44q3xin9QkMHv.jpg")
    );
    assert!(top.contains("class=\"title-logo\"") && top.contains("/w500/show-logo.png"));
    for (group, series, parent, child) in [
        ("tv", &tv, &season, &episode),
        ("anime", &anime, &anime_season, &anime_episode),
    ] {
        let page = html(check, &format!("/catalog?group={group}")).await;
        assert!(linked(&page, series));
        assert!(!page.contains("class=\"title-logo\""));
        let series_page = detail(check, series).await;
        assert!(series_page.contains("/w500/show-logo.png"));
        for id in [parent, child] {
            assert!(!detail(check, id).await.contains("class=\"title-logo\""));
            assert!(!linked(&page, id) && !linked(&top, id));
        }
        assert!(linked(&series_page, parent));
        assert!(!linked(&series_page, child));
        for invalid in ["id=\"rel-episode\"", "id=\"rel-placement\""] {
            assert!(!series_page.contains(invalid));
        }
        assert!(linked(&detail(check, parent).await, child));
        let child_page = detail(check, child).await;
        assert!(linked(&child_page, parent) && linked(&child_page, series));
    }
    assert!(!linked(&html(check, "/catalog?group=anime").await, &tv));
    assert!(!linked(&html(check, "/catalog?group=tv").await, &anime));
    assert!(
        detail(check, &tv)
            .await
            .contains("data-video-id=\"synthetic01\"")
    );
    let music = html(check, "/catalog?group=music").await;
    assert!(linked(&music, &mbid(1)) && !linked(&music, artist));
    let sort = music
        .split_once("aria-label=\"Sort catalogue\">")
        .unwrap()
        .1
        .split_once("</summary>")
        .unwrap()
        .0;
    assert!(sort.contains("Newest first"));
    assert!(music.contains("Latest 2026-03-02"));
    for id in [album.as_str(), &release, &remaster, track, &work] {
        assert!(!linked(&music, id) && !linked(&top, id));
    }
    let artist_page = detail(check, artist).await;
    assert!(linked(&artist_page, &album));
    check.api.get(&endpoint, 401).await;
    check
        .api
        .authenticated(
            &check.token,
            &format!("/v1/catalog/{episode}/discography"),
            404,
        )
        .await;
    let before_grouping = check.get(&endpoint).await;
    let items = rows(&before_grouping["items"]);
    assert_eq!(items.first().unwrap()["title"], "Digital edition");
    assert!(items.last().unwrap()["date"].is_null());
    let digital: Vec<_> = items
        .iter()
        .filter(|row| row["title"] == "Digital edition")
        .collect();
    assert_eq!(digital.len(), 1);
    let versions = rows(&digital[0]["versions"]);
    assert_eq!(
        versions
            .iter()
            .map(|row| text(&row["source"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["apple", "deezer"])
    );
    let tracks = rows(&digital[0]["track_lists"]);
    assert_eq!(tracks.len(), 1);
    assert!(rows(&digital[0]["grouped_by"]).contains(&json!("title_and_year")));
    assert_eq!(artist_page.matches("<b>Digital edition</b>").count(), 1);
    let edition = text(&tracks[0]);
    assert!(!detail(check, edition).await.contains("class=\"versions\""));
    assert!(
        detail(check, &format!("{edition}?tab=sources"))
            .await
            .contains("All Video Version")
    );
    let members: Vec<_> = versions.iter().map(|row| text(&row["entity_id"])).collect();
    grouping(check, artist, &episode, &endpoint, items, &members).await;

    let sources = detail(check, &format!("{album}?tab=sources")).await;
    assert!(linked(&sources, &release) && linked(&sources, &remaster));
    let album_page = detail(check, &album).await;
    assert!(!album_page.contains("class=\"versions\""));
    assert_eq!(album_page.matches("class=\"track-no\"").count(), 3);
    assert!(linked(&album_page, track) && !album_page.contains("class=\"paging\""));
    assert!(!artist_page.contains("class=\"paging\""));
    assert!(artist_page.contains("https://is1-ssl.mzstatic.com/image/300x300bb.jpg"));
    assert!(linked(&detail(check, &release).await, track));
    assert!(linked(&detail(check, track).await, &work));
    assert!(!linked(&artist_page, &release) && !linked(&artist_page, &remaster));
    assert!(linked(&artist_page, track) && linked(&artist_page, &work));
    assert!(!linked(&html(check, "/?q=One+recording").await, track));
    let recording = check.get("/v1/search?kind=recording&q=One+recording").await;
    assert!(rows(&recording).iter().any(|hit| hit["id"] == track));
    assert!(
        html(check, "/?q=unknown-catalogue-fixture")
            .await
            .contains("No records found")
    );
    assert!(html(check, "/providers").await.contains("MusicBrainz"));
    assert!(
        detail(check, &format!("{artist}?tab=sources"))
            .await
            .contains("Field selection")
    );
    assert!(
        detail(check, &format!("{artist}?tab=json"))
            .await
            .contains("Copy JSON")
    );
    check.api.get("/?sort=bogus", 400).await;
    check.api.get("/?group=bogus", 400).await;
    assert_eq!(check.db.sql(STATE).await, checkpoint);
    assert_eq!(check.stub.paths(), before);
}

async fn backend_metadata(backend: &Service, token: &str, args: &[&str]) -> Value {
    let mut command = vec!["metadata"];
    command.extend(args);
    let output = backend.cli_output(&command).await;
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(!stdout.contains(token) && !stderr.contains(token));
    assert!(output.status.success(), "{command:?}: {stderr}");
    serde_json::from_str(stdout).unwrap()
}

async fn grouping(
    check: &Check<'_>,
    artist: &str,
    episode: &str,
    endpoint: &str,
    items: &[Value],
    members: &[&str],
) {
    let count = "SELECT count(*) FROM discography_decision";
    let links = format!("/v1/catalog/{artist}/links?relation=store_release");
    let original = check.get(&links).await;
    for (action, selected, success) in [
        ("join", &[members[0], episode][..], false),
        ("separate", members, true),
        ("join", members, true),
        ("reset", members, true),
    ] {
        let mut args = vec!["catalog", "grouping", action, artist];
        args.extend(selected);
        args.extend(["--actor", "test", "--reason", "private review"]);
        let output = check.service.cli_result(&args, success).await;
        if !success {
            assert_eq!(check.db.sql(count).await, "0");
            continue;
        }
        assert!(!output.contains("private review"));
        let result: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(result, check.get(endpoint).await);
        match action {
            "separate" => assert_eq!(rows(&result["items"]).len(), items.len() + 1),
            "join" => assert_eq!(result["items"][0]["grouped_by"], json!(["operator_review"])),
            "reset" => assert_eq!(rows(&result["items"]), items),
            _ => unreachable!(),
        }
    }
    assert_eq!(check.db.sql(count).await, "6");
    let panel = format!("/catalog/{artist}/grouping");
    let origin = origin(check).await;
    let mut payload = json!({"action":"separate","members":members,"reason":"test pressings"});
    local_post(check, &panel, Some(&origin), None, &payload, 403).await;
    local_post(
        check,
        &panel,
        Some("http://other.invalid"),
        Some("review"),
        &payload,
        403,
    )
    .await;
    let mut invalid = payload.clone();
    invalid["members"] = json!([episode]);
    local_post(check, &panel, Some(&origin), Some("review"), &invalid, 400).await;
    assert_eq!(check.db.sql(count).await, "6");
    local_post(check, &panel, Some(&origin), Some("review"), &payload, 204).await;
    assert_eq!(
        rows(&check.get(endpoint).await["items"]).len(),
        items.len() + 1
    );
    payload["action"] = json!("join");
    local_post(check, &panel, Some(&origin), Some("review"), &payload, 204).await;
    assert!(
        rows(&check.get(endpoint).await["items"])
            .iter()
            .any(|row| row["confidence"] == 100)
    );
    payload["action"] = json!("reset");
    local_post(check, &panel, Some(&origin), Some("review"), &payload, 204).await;
    assert_eq!(rows(&check.get(endpoint).await["items"]), items);
    assert_eq!(check.get(&links).await, original);
}

pub(super) async fn local_lookups(check: &Check<'_>, artist: &str) {
    let edition = check
        .db
        .sql("SELECT entity_id FROM claim WHERE kind='release' AND scheme='apple' AND value='900'")
        .await;
    let endpoint = format!("/catalog/{artist}/lookup/{edition}");
    local_post(check, &endpoint, None, None, &Value::Null, 403).await;
    let album = json!({"wrapperType":"collection","collectionId":900,"collectionName":"Digital edition","artistId":5678,"artistName":"Ado","artworkUrl100":"https://is1-ssl.mzstatic.com/image/100x100bb.jpg"});
    let tracks: Vec<_> = (1..=37).map(|n| json!({
        "wrapperType":"track","kind":"song","collectionId":900,"trackId":3000+n,
        "trackName":format!("Test track {n}"),"trackNumber":n,"discNumber":1,"trackTimeMillis":123000,
        "artistName":"Ado","artistId":5678,"collectionName":"Digital edition"
    })).collect();
    check.stub.json_route(LOOKUP, move |url| {
        let id = url.query_pairs().find(|(k, _)| k == "id").unwrap().1;
        if id == "900" {
            assert!(
                url.query_pairs()
                    .any(|(key, value)| key == "entity" && value == "song")
            );
            let mut unrelated = tracks[0].clone();
            unrelated["collectionId"] = json!(123);
            let mut results = vec![album.clone()];
            results.extend(tracks.clone());
            results.push(unrelated);
            json!({"results":results})
        } else {
            assert_eq!(id, "3037");
            json!({"results":[tracks.last().unwrap()]})
        }
    });
    let before = check.stub.paths();
    let count = check.stub.count(LOOKUP);
    let origin = origin(check).await;
    let preview = detail(check, &format!("{edition}?from={artist}")).await;
    assert!(preview.contains("Digital edition") && preview.contains(&endpoint));
    local_post(check, &endpoint, Some(&origin), None, &Value::Null, 403).await;
    local_post(
        check,
        &endpoint,
        Some("https://example.test"),
        Some("lookup"),
        &Value::Null,
        403,
    )
    .await;
    local_post(
        check,
        &format!("/catalog/{edition}/lookup/{artist}"),
        Some(&origin),
        Some("lookup"),
        &Value::Null,
        404,
    )
    .await;
    assert_eq!(check.api.get(&endpoint, 200).await.json(), "unknown");
    assert_eq!(check.stub.paths(), before);
    open_link(check, &endpoint, &origin).await;
    let recording = check.db.sql("SELECT entity_id FROM claim WHERE kind='recording' AND scheme='apple' AND value='3037'").await;
    let page = detail(check, &edition).await;
    assert_eq!(page.matches("class=\"track-no\"").count(), 37);
    assert!(page.contains("Test track 37"));
    assert!(page.contains(&format!("/catalog/{recording}?from={edition}")));
    assert!(!page.contains("class=\"paging\""));
    assert_eq!(check.stub.count(LOOKUP), count + 1);
    open_link(
        check,
        &format!("/catalog/{edition}/lookup/{recording}"),
        &origin,
    )
    .await;
    assert!(detail(check, &recording).await.contains("2:03"));
    assert_eq!(check.stub.count(LOOKUP), count + 2);
}

async fn open_link(check: &Check<'_>, path: &str, origin: &str) {
    let start = || local_post(check, path, Some(origin), Some("lookup"), &Value::Null, 200);
    assert_eq!(start().await.json(), "pending");
    eventually("local lookup ready", async || {
        let state = check.api.get(path, 200).await.json();
        (state == "ready").then_some(())
    })
    .await;
    assert_eq!(start().await.json(), "ready");
}
