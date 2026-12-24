use reqwest::{Method, header};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Api, Database, Postgres, Service};

fn translation(tag: &str, data: Value) -> Value {
    let (language, region) = tag.split_once('-').unwrap();
    json!({"iso_639_1": language, "iso_3166_1": region, "data": data})
}

fn includes(body: &str, expected: &[&str]) {
    for value in expected {
        assert!(body.contains(value), "missing {value}");
    }
}

async fn page(api: &Api, id: &str, query: &str) -> String {
    api.get(&format!("/catalog/{id}{query}"), 200)
        .await
        .text()
        .to_owned()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn localized_editions_and_changes() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "languages"]).await;
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let api = server.api();
    movie(&api, &token, &fixture, &db, &service).await;
    series(&api, &token, &fixture).await;
    music(&api, &token, &fixture).await;
    worker.stop().await;
    server.stop().await;
}

async fn movie(api: &Api, token: &str, fixture: &Movies, db: &Database<'_>, service: &Service) {
    let mut document = json!({"id": 77, "title": "Flower", "overview": "English plot.", "original_title": "花", "original_language": "ja",
    "translations": {"translations": [
        translation("da-DK", json!({"title": "Blomst", "overview": "En dansk tekst."})),
        translation("ja-JP", json!({"overview": "映画のあらすじ。"})),
        translation("fr-FR", json!({"overview": "Une fleur."})),
        translation("zh-TW", json!({"title": "花兒"})),
        translation("sv-SE", json!({"title": " ", "overview": ""})),
    ]}});
    fixture.document("/3/movie/77", document.clone());
    let id = api.discover(token, "movie", "77").await;
    let path = format!("/v1/catalog/{id}");
    let calls = fixture.paths();
    let jobs = db.sql("SELECT count(*) FROM river_job").await;
    let english = api
        .send(api.request(Method::GET, &path, Some(token)), 200)
        .await;
    let base_tag = &english.headers[header::ETAG];
    let english = english.json();
    assert_eq!(english["record"]["title"], "Flower");
    assert_eq!(
        english["available_languages"],
        json!(["da-DK", "en-US", "fr-FR", "ja", "ja-JP", "zh-TW"])
    );
    let localized = api
        .send(
            api.request(Method::GET, &format!("{path}?language=DA-dk"), Some(token))
                .header(header::IF_NONE_MATCH, base_tag),
            200,
        )
        .await;
    let translated_tag = &localized.headers[header::ETAG];
    assert_ne!(base_tag, translated_tag);
    api.send(
        api.request(Method::GET, &format!("{path}?language=da"), Some(token))
            .header(header::IF_NONE_MATCH, translated_tag),
        304,
    )
    .await;
    let localized = localized.json();
    assert_eq!(localized["revision"], english["revision"]);
    let record = &localized["record"];
    assert_eq!(record["language"], "en-US");
    assert_eq!(record["title"], "Blomst");
    assert_eq!(record["overview"], "En dansk tekst.");
    let aliases = record["aliases"].as_array().unwrap();
    assert!(aliases.contains(&json!("Flower")) && !aliases.contains(&record["title"]));
    assert_eq!(record["evidence"]["overview"]["language"], "da-DK");
    assert_eq!(
        api.authenticated(token, &format!("{path}/sources?language=da"), 200)
            .await["result"],
        localized
    );
    assert_eq!(
        api.authenticated(token, "/v1/search?q=flower&language=da", 200)
            .await[0]["title"],
        "Blomst"
    );
    let ja = api
        .authenticated(token, &format!("{path}?language=ja"), 200)
        .await["record"]
        .take();
    assert_eq!(ja["title"], "花");
    assert_eq!(ja["overview"], "映画のあらすじ。");
    assert_eq!(ja["evidence"]["title"]["language"], "ja");
    let french = api
        .authenticated(token, &format!("{path}?language=fr-CA"), 200)
        .await["record"]
        .take();
    assert_eq!(french["title"], "Flower");
    assert_eq!(french["overview"], "Une fleur.");
    assert_eq!(french["evidence"]["title"]["language"], "en-US");
    assert_eq!(french["evidence"]["overview"]["language"], "fr-FR");
    for (tag, title) in [("zh-CN", "Flower"), ("zh-HK", "花兒")] {
        assert_eq!(
            api.authenticated(token, &format!("{path}?language={tag}"), 200)
                .await["record"]["title"],
            title
        );
    }
    api.authenticated(token, &format!("{path}?language=zz-XX"), 400)
        .await;

    let html = page(api, &id, "?lang=da&tab=overview").await;
    includes(
        &html,
        &[
            "class=\"locales\"",
            "name=\"lang\"",
            "value=\"da\" selected",
            "name=\"tab\" value=\"overview\"",
            "En dansk tekst.",
            "?lang=da&amp;tab=sources",
            "<html lang=\"da\">",
            "lang=\"da-DK\" dir=\"auto\"",
            &format!("<link rel=\"canonical\" href=\"https://heya.media/catalog/{id}?lang=da\">"),
            &format!("hreflang=\"x-default\" href=\"https://heya.media/catalog/{id}\""),
        ],
    );
    assert!(!html.contains("value=\"sv\""));
    for (input, output) in [
        ("?language=da-DK&tab=overview", Some("lang=da&tab=overview")),
        ("?language=en-US", None),
    ] {
        let reply = api.get(&format!("/catalog/{id}{input}"), 200).await;
        assert_eq!(reply.url.path(), format!("/catalog/{id}"));
        assert_eq!(reply.url.query(), output);
    }
    includes(
        &page(api, &id, "?language=fr&tab=sources").await,
        &["Language · Overview only", "name=\"tab\" value=\"sources\""],
    );
    assert!(page(api, &id, "").await.contains("English plot."));
    assert!(
        page(api, &id, "?language=da&region=fr")
            .await
            .contains("name=\"region\" value=\"FR\"")
    );
    assert_eq!(fixture.paths(), calls);
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, jobs);

    // Updating one translation still advances the original edition's revision.
    let cursor = api.authenticated(token, "/v1/changes", 200).await;
    let batch = json!({"language":"da", "items":[{"id":id,"language":"en-US","revision":english["revision"]}]});
    assert_eq!(
        api.post(token, "/v1/batch", &batch, 200).await[0]["state"],
        "unchanged"
    );
    document["translations"]["translations"][0]["data"]["overview"] = json!("Ændret tekst.");
    fixture.document("/3/movie/77", document);
    db.sql("UPDATE source_record SET fresh_until=now() WHERE provider='tmdb'")
        .await;
    let receipt = api
        .post(token, &format!("{path}/ensure"), &json!({}), 202)
        .await;
    api.wait_ready(token, &receipt).await;
    let refreshed = api
        .send(
            api.request(Method::GET, &format!("{path}?language=da"), Some(token))
                .header(header::IF_NONE_MATCH, translated_tag),
            200,
        )
        .await
        .json();
    assert_eq!(refreshed["record"]["overview"], "Ændret tekst.");
    assert_eq!(
        api.authenticated(token, &path, 200).await["record"],
        english["record"]
    );
    assert_eq!(
        refreshed["revision"].as_u64().unwrap(),
        english["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        api.post(token, "/v1/batch", &batch, 200).await[0]["state"],
        "changed"
    );
    service.cli(&["catalog", "rebuild", &id]).await;
    let change_path = format!(
        "/v1/changes?stream_id={}&after={}",
        cursor["stream_id"].as_str().unwrap(),
        cursor["head"]
    );
    let result = api.authenticated(token, &change_path, 200).await;
    let changes = result["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["action"], "upsert");
    assert_eq!(changes[0]["language"], "en-US");
    assert_eq!(changes[0]["revision"], refreshed["revision"]);
    assert_eq!(db.sql("SELECT count(*) FROM projection").await, "1");
    assert_eq!(fixture.count("/3/movie/77"), 2);
}

async fn series(api: &Api, token: &str, fixture: &Movies) {
    fixture.document("/3/tv/58", json!({"id":58,"name":"TV show",
        "translations":{"translations":[translation("da-DK",json!({"name":"Serie"}))]},"external_ids":{"tvdb_id":58}}));
    fixture.document("/v4/series/58/extended", json!({"data":{"id":58,"name":"TV show","episodes":[{"id":59,"seasonNumber":1,"number":1}]}}));
    let id = api.discover(token, "tv", "58").await;
    let receipt = api
        .post(
            token,
            &format!("/v1/catalog/{id}/ensure?section=tvdb"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(token, &receipt).await;
    assert!(
        page(api, &id, "?language=da")
            .await
            .contains("?lang=da&amp;order=tvdb&amp;season=1#details")
    );
    includes(
        &page(api, &id, "?lang=da&order=tvdb&season=1").await,
        &[
            "?lang=da#details",
            "name=\"order\" value=\"tvdb\"",
            "name=\"season\" value=\"1\"",
            "?lang=da&amp;tab=sources&amp;order=tvdb&amp;season=1",
        ],
    );
}

async fn music(api: &Api, token: &str, fixture: &Movies) {
    for (number, translated) in [(1, true), (2, false)] {
        let mbid = format!("00000000-0000-4000-8000-{number:012}");
        let mut aliases = vec![json!({"name":"Fleur","locale":"fr","primary":false})];
        if translated {
            aliases.insert(0, json!({"name":"花","locale":"ja","primary":true}));
        }
        fixture.document(
            &format!("/ws/2/release-group/{mbid}"),
            json!({"id":mbid,"title":"Album","primary-type":"Album","aliases":aliases}),
        );
        let id = api
            .discover_by(token, "release_group", "musicbrainz", &mbid)
            .await;
        let album = api
            .authenticated(token, &format!("/v1/catalog/{id}?language=ja"), 200)
            .await;
        assert_eq!(album["record"]["language"], "und");
        assert_eq!(
            album["available_languages"],
            if translated {
                json!(["ja-JP"])
            } else {
                json!([])
            }
        );
        assert_eq!(
            album["record"]["title"],
            if translated { "花" } else { "Album" }
        );
        assert_eq!(
            page(api, &id, "").await.contains("class=\"locales\""),
            translated
        );
    }
    let mbid = "00000000-0000-4000-8000-000000000003";
    fixture.document(&format!("/ws/2/release-group/{mbid}"), json!({"id":mbid,"title":"残夢","primary-type":"Album",
        "aliases":[{"name":"Zanmu","locale":"en","primary":true}],"relations":[{"url":{"resource":"https://www.wikidata.org/wiki/Q876"}}]}));
    let id = api
        .discover_by(token, "release_group", "musicbrainz", mbid)
        .await;
    let path = format!("/v1/catalog/{id}");
    let album = api.authenticated(token, &path, 200).await;
    assert_eq!(album["available_languages"], json!(["en-US", "und"]));
    assert_eq!(album["record"]["title"], "Zanmu");
    assert_eq!(
        api.authenticated(token, &format!("{path}?language=und"), 200)
            .await["record"]["title"],
        "残夢"
    );
    assert!(page(api, &id, "").await.contains("Original title"));
    assert!(
        page(api, &id, "?language=und")
            .await
            .contains("value=\"und\" selected")
    );
    api.post(
        token,
        &format!("{path}/ensure?language=und"),
        &json!({}),
        400,
    )
    .await;
    fixture.document("/wiki/Special:EntityData/Q876.json", json!({"entities":{"Q876":{"id":"Q876","type":"item",
        "labels":{"ja":{"value":"残夢"},"en":{"value":"Other title"}},"aliases":{"da":[{"value":"Nickname"}]}}}}));
    let receipt = api
        .post(
            token,
            &format!("{path}/ensure?section=wikidata"),
            &json!({}),
            202,
        )
        .await;
    api.wait_ready(token, &receipt).await;
    let labeled = api.authenticated(token, &path, 200).await;
    assert_eq!(labeled["available_languages"], json!(["en-US", "ja-JP"]));
    assert_eq!(labeled["record"]["title"], "Zanmu");
    assert!(
        labeled["record"]["aliases"]
            .as_array()
            .unwrap()
            .contains(&json!("Nickname"))
    );
    assert_eq!(
        api.authenticated(token, &format!("{path}?language=ja"), 200)
            .await["record"]["title"],
        "残夢"
    );
}
