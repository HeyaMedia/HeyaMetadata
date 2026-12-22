use std::io::Write;

use axum::{Json, response::IntoResponse};
use flate2::{Compression, write::GzEncoder};
use reqwest::{Method, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Postgres, Service, eventually};

const SPOTIFY: &str = "0123456789ABCDEFGHIJKL";
const WIDE: &str = "https://resources.tidal.com/images/wide.png";
const CARD: &str = "https://resources.tidal.com/images/card.png";
const PORTRAIT: &str = "https://assets.fanart.tv/fanart/d.jpg";

fn mbid(n: u128) -> Uuid {
    Uuid::from_u128(0x00000000_0000_4000_8000_000000000000 + n)
}

fn login_routes(stub: &Movies) {
    stub.request_route("/v4/login", |parts, body| {
        assert_eq!(parts.method, Method::POST);
        assert_eq!(
            serde_json::from_slice::<Value>(body).unwrap(),
            json!({"apikey":"fixture"})
        );
        Json(json!({"data":{"token":"fake-tv-session"}})).into_response()
    });
    stub.request_route("/", |parts, body| {
        assert_eq!(parts.method, Method::POST);
        assert_eq!(serde_json::from_slice::<Value>(body).unwrap()["variables"]["id"], 12001);
        Json(json!({"data":{"Media":{"id":12001,"type":"ANIME","title":{"english":"Second part","native":"日本語"}}}})).into_response()
    });
    for (path, token) in [
        ("/api/token", "fake-spotify-session"),
        ("/v1/oauth2/token", "fake-tidal-session"),
    ] {
        stub.request_route(path, move |parts, body| {
            assert_eq!(parts.method, Method::POST);
            assert!(
                parts.headers[header::AUTHORIZATION]
                    .to_str()
                    .unwrap()
                    .starts_with("Basic ")
            );
            assert_eq!(body.as_ref(), b"grant_type=client_credentials");
            Json(json!({"access_token":token,"expires_in":3600})).into_response()
        });
    }
    for id in [810, 811] {
        stub.request_route(&format!("/v4/series/{id}/extended"), move |parts, _| {
            assert_eq!(parts.method, Method::GET);
            assert_eq!(
                parts.headers[header::AUTHORIZATION],
                "Bearer fake-tv-session"
            );
            Json(json!({"data":{"id":id,"name":format!("Show {id}")}})).into_response()
        });
    }
    stub.request_route("/v2/artists/123", |parts, _| {
        assert_eq!(parts.method, Method::GET);
        assert_eq!(
            parts.headers[header::AUTHORIZATION],
            "Bearer fake-tidal-session"
        );
        Json(
            json!({"data":{"type":"artists","id":"123","attributes":{"name":"Fixture"}},"included":[
                {"type":"artists","id":"123","attributes":{"name":"Self"}},
                {"type":"artists","id":"456","attributes":{"name":"Friend"}},
                {"type":"artworks","id":"99","attributes":{"mediaType":"IMAGE","files":[
                    {"href":WIDE,"meta":{"width":1280}},
                    {"href":"https://resources.tidal.com/images/tiny.png","meta":{"width":80}},
                    {"href":CARD,"meta":{"width":320}}
                ]}}
            ]}),
        )
        .into_response()
    });
    stub.request_route(&format!("/v1/artists/{SPOTIFY}"), |parts, _| {
        assert_eq!(parts.method, Method::GET);
        assert_eq!(parts.headers[header::AUTHORIZATION], "Bearer fake-spotify-session");
        Json(json!({"id":SPOTIFY,"type":"artist","external_urls":{"spotify":format!("https://open.spotify.com/artist/{SPOTIFY}")}})).into_response()
    });
}

fn document_routes(stub: &Movies) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(br#"<anime id="16000"><type>TV Series</type><titles><title type="main">First part</title></titles><episodes><episode id="99"><epno type="2">S1</epno></episode></episodes></anime>"#).unwrap();
    let xml = gzip.finish().unwrap();
    stub.request_route("/httpapi", move |parts, _| {
        assert_eq!(parts.method, Method::GET);
        assert!(!parts.headers.contains_key(header::AUTHORIZATION));
        let query = reqwest::Url::parse(&format!("http://fixture{}", parts.uri)).unwrap();
        let aids: Vec<_> = query
            .query_pairs()
            .filter_map(|(name, value)| (name == "aid").then_some(value))
            .collect();
        assert_eq!(aids, ["16000"]);
        ([(header::CONTENT_ENCODING, "gzip")], xml.clone()).into_response()
    });
    let first = mbid(41);
    let second = mbid(42);
    for (path, document) in [
        (
            "/3/tv/1200".into(),
            serde_json::from_str(include_str!("../fixtures/series-1200.synthetic.json")).unwrap(),
        ),
        (
            "/v2/anime/41000".into(),
            json!({"id":41000,"title":"First part","media_type":"tv","alternative_titles":{"ja":"テスト"}}),
        ),
        (
            "/api/edge/anime/790".into(),
            json!({"data":{"type":"anime","id":"790","attributes":{"canonicalTitle":"Second part","titles":{"en":"Second part"}}}}),
        ),
        (
            format!("/ws/2/artist/{first}"),
            json!({"id":first,"name":"<script>unsafe</script> & Co","relations":[
                {"url":{"resource":format!("https://open.spotify.com/artist/{SPOTIFY}")}},
                {"url":{"resource":"https://tidal.com/browse/artist/123"}},
                {"url":{"resource":"https://www.wikidata.org/wiki/Q567"}}
            ]}),
        ),
        (
            format!("/ws/2/artist/{second}"),
            json!({"id":second,"name":"Conflict","release-groups":[{"id":mbid(101),"title":"Linked album"},{"id":mbid(102),"title":"Unlinked album"}],"relations":[
                {"url":{"resource":"https://tidal.com/artist/111"}},
                {"url":{"resource":"https://tidal.com/artist/222"}}
            ]}),
        ),
        (
            "/wiki/Special:EntityData/Q567.json".into(),
            json!({"entities":{"Q567":{"type":"item","id":"Q567","labels":{"da":{"value":"Dansk navn"}}}}}),
        ),
        (
            format!("/v3.2/music/{first}"),
            json!({"mbid_id":first,"artistthumb":[
            {"url":"https://assets.fanart.tv/a.jpg","likes":"2"},
            {"url":"https://assets.fanart.tv/b.jpg","likes":0},
            {"url":"https://assets.fanart.tv/c.jpg","likes":"-1"},
            {"url":PORTRAIT,"likes":12,"width":"1000","height":"500"},
            {"url":PORTRAIT,"likes":"3"}
        ],"hdmusiclogo":[{"url":"https://assets.fanart.tv/artist-logo.png"}]}),
        ),
        (
            format!("/v3.2/music/{second}"),
            json!({"mbid_id":second,"albums":[
                {"release_group_id":mbid(101),"albumcover":[{"url":"https://assets.fanart.tv/z.jpg","likes":"17"},{"url":"https://assets.fanart.tv/a.jpg","likes":"3"}]},
                {"release_group_id":mbid(102),"albumcover":[{"url":"https://example.test/foreign.jpg"}]},
                {"release_group_id":mbid(103),"albumcover":[{"url":"https://assets.fanart.tv/unlisted.jpg"}]}
            ]}),
        ),
        (
            "/2.0/".into(),
            json!({"artist":{"name":"Conflict","mbid":first,"stats":{"listeners":"600"}}}),
        ),
        (
            "/work/detail/123.json".into(),
            json!({"status":{"success":"true"},"composer":{"id":"213","name":"Composer"},"work":{"id":"123","title":"Symphony","genre":"Classical"}}),
        ),
    ] {
        stub.document(&path, document);
    }
}

struct Catalog<'a> {
    api: Api,
    token: &'a str,
    stub: &'a Movies,
}

impl Catalog<'_> {
    async fn fetch(&self, kind: &str, scheme: &str, id: &str) -> String {
        self.api.discover_by(self.token, kind, scheme, id).await
    }

    async fn get(&self, path: &str) -> Value {
        self.api.authenticated(self.token, path, 200).await
    }

    async fn record(&self, id: &str) -> Value {
        self.get(&format!("/v1/catalog/{id}")).await["record"].take()
    }

    async fn ensure(&self, id: &str, section: &str, status: u16) -> Value {
        self.api
            .post(
                self.token,
                &format!("/v1/catalog/{id}/ensure?section={section}"),
                &json!({}),
                status,
            )
            .await
    }

    async fn enrich(&self, id: &str, section: &str, expected: &str) -> Value {
        let ticket = self.ensure(id, section, 202).await;
        assert_eq!(ticket["state"], "pending");
        let path = format!("/v1/requests/{}", ticket["request_id"].as_str().unwrap());
        eventually(section, async || {
            let row = self.get(&path).await;
            match row["state"].as_str().unwrap() {
                "running" | "queued" => None,
                state => {
                    assert_eq!(state, expected, "{row}");
                    Some(row)
                }
            }
        })
        .await
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn optional_provider_authentication_and_catalog_privacy() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    login_routes(&stub);
    document_routes(&stub);
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_ENABLED", "fixture_login".into());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "test"]).await;
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let catalog = Catalog {
        api: server.api(),
        token: &token,
        stub: &stub,
    };
    let (artist, ambiguous) = artists(&catalog).await;
    let work = catalog.fetch("work", "openopus", "123").await;
    assert_eq!(catalog.record(&work).await["counts"]["artist"], 1);
    let anime = catalog.fetch("anime", "tmdb", "1200").await;
    catalog.ensure(&anime, "anidb:16000", 400).await;
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cours.json");
    service
        .cli(&["catalog", "import", &anime, "anime_lists", fixture])
        .await;
    catalog.ensure(&anime, "anidb:16002", 400).await;
    for section in ["anidb:16000", "mal:41000", "anilist:12001", "kitsu:790"] {
        assert_eq!(
            catalog.enrich(&anime, section, "ready").await["attempts"],
            1
        );
    }
    let record = catalog.record(&anime).await;
    assert_eq!(record["counts"]["franchise"], 1);
    assert_eq!(record["counts"]["entry_title"], 3);
    assert_eq!(record["title"], "Example Expedition");
    assert_eq!(stub.count("/httpapi"), 1);
    assert!(
        !db.sql("SELECT document FROM source_record UNION ALL SELECT args FROM river_job")
            .await
            .contains("fake-")
    );
    let prior = stub.paths();
    let local = service.start("serve").await;
    rendering(&local.api(), &artist, &ambiguous).await;
    local.stop().await;
    assert!(
        catalog
            .api
            .get(&format!("/catalog/{artist}"), 200)
            .await
            .text()
            .contains("Combined metadata")
    );
    assert!(!catalog.api.get("/", 200).await.text().contains("unsafe"));
    assert_eq!(stub.paths(), prior);
    worker.stop().await;
    server.stop().await;
}

async fn artists(catalog: &Catalog<'_>) -> (String, String) {
    catalog.fetch("tv", "tvdb", "810").await;
    catalog.fetch("tv", "tvdb", "811").await;
    assert_eq!(catalog.stub.count("/v4/login"), 1);
    let artist = catalog
        .fetch("artist", "musicbrainz", &mbid(41).to_string())
        .await;
    assert_eq!(catalog.record(&artist).await["ids"]["spotify"], SPOTIFY);
    for section in ["tidal", "spotify"] {
        assert_eq!(
            catalog.enrich(&artist, section, "ready").await["attempts"],
            2
        );
    }
    let record = catalog.record(&artist).await;
    assert_eq!(record["counts"]["similar"], 1);
    let photo = record["artwork"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source"] == "tidal")
        .unwrap();
    assert_eq!(photo["path"], WIDE);
    assert_eq!(photo["thumbnail"], CARD);
    assert_eq!(catalog.stub.count("/api/token"), 1);
    assert_eq!(catalog.stub.count("/v1/oauth2/token"), 1);
    for section in ["artwork", "wikidata"] {
        assert_eq!(
            catalog.enrich(&artist, section, "ready").await["attempts"],
            1
        );
    }
    let record = catalog.record(&artist).await;
    assert_eq!(record["artwork"][0]["source"], "fanart");
    let photos: Vec<_> = record["artwork"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["category"] == "artistthumb")
        .collect();
    assert_eq!(
        photos
            .iter()
            .map(|row| row["likes"].as_u64())
            .collect::<Vec<_>>(),
        [Some(12), Some(2), Some(0), None]
    );
    assert_eq!(photos[0]["width"], 1000);
    assert_eq!(photos[0]["height"], 500);
    assert_eq!(photos[0]["path"], PORTRAIT);
    assert!(
        record["aliases"]
            .as_array()
            .unwrap()
            .contains(&json!("Dansk navn"))
    );
    let danish = catalog
        .get(&format!("/v1/catalog/{artist}?language=da"))
        .await;
    assert!(
        danish["available_languages"]
            .as_array()
            .unwrap()
            .contains(&json!("da-DK"))
    );
    assert_eq!(danish["record"]["title"], "Dansk navn");
    assert_eq!(danish["record"]["evidence"]["title"]["source"], "wikidata");

    let ambiguous = catalog
        .fetch("artist", "musicbrainz", &mbid(42).to_string())
        .await;
    assert!(
        catalog.record(&ambiguous).await["ids"]
            .get("tidal")
            .is_none()
    );
    assert_eq!(
        catalog.enrich(&ambiguous, "artwork", "ready").await["attempts"],
        1
    );
    let path = format!("/v1/catalog/{ambiguous}");
    let saved = catalog.get(&path).await;
    assert!(
        saved["record"]["artwork"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    let links = catalog
        .get(&format!("{path}/links?relation=release_group"))
        .await;
    let groups = links["links"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        catalog
            .stub
            .count(&format!("/ws/2/release-group/{}", mbid(103))),
        0
    );
    let cover = |id| {
        groups
            .iter()
            .find(|group| group["target"]["value"] == json!(mbid(id)))
            .unwrap()
    };
    assert_eq!(cover(101)["image"], "https://assets.fanart.tv/z.jpg");
    assert_eq!(cover(101)["image_likes"], 17);
    assert_eq!(cover(101)["image_source"], "fanart");
    assert_eq!(cover(101)["source"], "musicbrainz");
    assert!(cover(102)["image"].is_null());
    let conflict = catalog.enrich(&ambiguous, "lastfm", "failed").await;
    assert_eq!(conflict["error_code"], "identity_conflict");
    assert_eq!(catalog.get(&path).await, saved);
    assert_eq!(catalog.stub.count("/2.0/"), 1);
    catalog.ensure(&ambiguous, "tidal", 400).await;
    (artist, ambiguous)
}

fn cached_image(url: &str) -> String {
    let key = Sha256::new()
        .chain_update(512_u32.to_le_bytes())
        .chain_update(url)
        .finalize();
    format!("/images/v1/{}.webp", hex::encode(key))
}

async fn rendering(api: &Api, artist: &str, ambiguous: &str) {
    let listing = api.get("/catalog?group=music", 200).await;
    assert!(
        listing
            .text()
            .contains("&lt;script&gt;unsafe&lt;/script&gt;")
    );
    assert!(!listing.text().contains("<script>"));
    assert_eq!(listing.headers[header::CACHE_CONTROL], "private, no-store");
    let path = format!("/catalog/{artist}");
    let profile = api.get(&path, 200).await;
    let gallery = api.get(&format!("{path}?tab=artwork"), 200).await;
    let gallery = gallery.text();
    for expected in [
        format!("href=\"{PORTRAIT}\""),
        format!(
            "src=\"{}\"",
            cached_image("https://assets.fanart.tv/bigpreview/d.jpg")
        ),
        format!("href=\"{WIDE}\""),
        format!("src=\"{}\"", cached_image(CARD)),
    ] {
        assert!(
            gallery.contains(&expected),
            "archive gallery missing {expected}"
        );
    }
    for original in [PORTRAIT, WIDE] {
        assert!(!gallery.contains(&format!("src=\"{original}\"")));
        assert!(!gallery.contains(&format!("src=\"{}\"", cached_image(original))));
    }
    let position = |label| gallery.find(label).unwrap();
    assert!(
        position(">12 likes") < position(">2 likes") && position(">2 likes") < position(">0 likes")
    );
    for expected in [
        "Combined metadata",
        "<h1><img class=\"title-logo\"",
        &cached_image("https://assets.fanart.tv/artist-logo.png"),
        "&lt;script&gt;unsafe&lt;/script&gt; &amp; Co</span></h1>",
    ] {
        assert!(
            profile.text().contains(expected),
            "profile missing {expected}"
        );
    }
    assert!(
        api.get(&format!("/catalog/{ambiguous}"), 200)
            .await
            .text()
            .contains(&cached_image("https://assets.fanart.tv/z.jpg"))
    );
    assert!(
        api.get("/catalog?q=Expedition", 200)
            .await
            .text()
            .contains("Example Expedition")
    );
    assert!(
        api.get("/status", 200)
            .await
            .text()
            .contains("data-stat=\"movies.cached\"")
    );
    api.get(&format!("/v1/catalog/{artist}"), 401).await;
    let visitor = api
        .send(
            api.request(Method::GET, &path, None)
                .header(header::HOST, "heya.media")
                .header("x-forwarded-for", "203.0.113.8"),
            200,
        )
        .await;
    assert!(
        visitor
            .text()
            .contains(&cached_image("https://assets.fanart.tv/artist-logo.png"))
    );
    assert!(!visitor.text().contains("Combined metadata"));
}
