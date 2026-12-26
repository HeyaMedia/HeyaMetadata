//! The MusicBrainz API from our own copy: the requests that a client sends, on
//! a port of its own.
use serde_json::Value;

use super::support::{Postgres, Service};

const TREE: &str = include_str!("musicbrainz_api.sql");

fn id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

struct Port {
    client: reqwest::Client,
    origin: String,
}

impl Port {
    async fn ask(&self, path: &str, asked: &[(&str, &str)], code: u16) -> Value {
        let mut address = reqwest::Url::parse(&format!("{}{path}", self.origin)).unwrap();
        address.query_pairs_mut().extend_pairs(asked);
        let answer = self.client.get(address.clone()).send().await.unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        assert_eq!(status, code, "{address}\n{text}");
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("{address}\n{text}"))
    }

    async fn search(&self, kind: &str, query: &str) -> Value {
        self.ask(
            &format!("/ws/2/{kind}"),
            &[("query", query), ("fmt", "json")],
            200,
        )
        .await
    }
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("no list: {list}"))
        .iter()
        .map(|doc| doc["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_musicbrainz_api_answers_from_our_copy() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(TREE).await;

    // Off unless asked for, and never on the public address.
    let running = service.start("serve").await;
    assert!(!running.log().contains("answering the MusicBrainz API"));
    running.api().get("/ws/2/artist?query=ada", 404).await;
    running.stop().await;

    service
        .settings
        .insert("HEYA_METADATA_MUSICBRAINZ_LISTEN", "127.0.0.1:0".into());
    let running = service.start("serve").await;
    let address = super::support::eventually("the address of the API", async || {
        running.log().lines().find_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            Some(event["fields"]["listen"].as_str()?.to_owned())
        })
    })
    .await;
    running.api().get("/ws/2/artist?query=ada", 404).await;
    let port = Port {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        origin: format!("http://{address}"),
    };

    // Artists: the exact name first, then by alias. A name that only holds the
    // words comes behind.
    let found = port.search("artist", r#"artist:"Ada Lane""#).await;
    assert_eq!(ids(&found["artists"]), [id(1), id(2)], "{found}");
    assert_eq!(found["artists"][0]["score"], 100);
    assert!(
        found["artists"][1]["score"].as_i64().unwrap() < 100,
        "{found}"
    );
    assert_eq!(found["count"], 2);
    let strict = port.search("artist", r#"artist:"Lady A""#).await;
    assert_eq!(strict["count"], 0, "an alias is no name: {strict}");
    let wide = port.search("artist", "lady a").await;
    assert_eq!(ids(&wide["artists"]), [id(1)], "{wide}");
    assert_eq!(wide["artists"][0]["aliases"][0]["name"], "Lady A");

    // Releases and recordings with their artist, escaped characters included.
    let found = port
        .search("release", r#"release:"First Light" AND artist:"Ada Lane""#)
        .await;
    assert_eq!(ids(&found["releases"]), [id(20)], "{found}");
    let release = &found["releases"][0];
    assert_eq!(release["track-count"], 2, "{release}");
    assert_eq!(
        release["release-group"]["primary-type"], "Album",
        "{release}"
    );
    assert_eq!(
        release["artist-credit"][0]["artist"]["sort-name"],
        "Lane, Ada"
    );
    assert_eq!(release["label-info"][0]["label"]["name"], "Small Label");
    let found = port.search("release", "barcode:12345678905").await;
    assert_eq!(
        ids(&found["releases"]),
        [id(20)],
        "without its first zero: {found}"
    );
    for query in [
        r#"recording:"Why\/Not \(Live\)" AND artist:"Ada Lane""#.to_owned(),
        format!(r#"arid:{} AND recording:"Why/Not""#, id(1)),
        "why not live AND artist:(ada lane)".to_owned(),
        format!("rid:{} OR rid:{}", id(31), id(99)),
        "isrc:qqaaa2600001".to_owned(),
    ] {
        let found = port.search("recording", &query).await;
        assert_eq!(ids(&found["recordings"]), [id(31)], "{query}: {found}");
        let on = &found["recordings"][0]["releases"][0];
        assert_eq!(on["release-group"]["id"], id(10), "{found}");
        assert_eq!(on["media"][0]["track"][0]["number"], "2", "{found}");
        assert_eq!(on["media"][0]["track-count"], 2, "{found}");
    }
    let found = port
        .search(
            "release-group",
            &format!(
                "arid:({} OR {}) AND firstreleasedate:[2026-01-01 TO 2026-12-31] AND (primarytype:album OR primarytype:ep)",
                id(1),
                id(2)
            ),
        )
        .await;
    assert_eq!(ids(&found["release-groups"]), [id(11)], "{found}");
    // A title alone: the same one first, then those that hold it.
    let found = port.search("recording", "morning").await;
    assert_eq!(ids(&found["recordings"]), [id(30)], "{found}");
    let found = port.search("release-group", "light").await;
    assert_eq!(found["count"], 2, "{found}");
    let found = port.search("label", r#"label:"Small Label""#).await;
    assert_eq!(ids(&found["labels"]), [id(40)], "{found}");
    // A record that only a shop knows is not one of MusicBrainz.
    let found = port.search("artist", r#"artist:"Shop Only""#).await;
    assert_eq!(found["count"], 0, "{found}");

    // Lookups give what was asked for and nothing else.
    let path = format!("/ws/2/release/{}", id(20));
    let inc = "recordings+artist-credits+labels+media+release-groups";
    let release = port.ask(&path, &[("inc", inc), ("fmt", "json")], 200).await;
    let track = &release["media"][0]["tracks"][1];
    assert_eq!(track["recording"]["id"], id(31), "{release}");
    let credits: Vec<Vec<&str>> = release["media"][0]["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| {
            let names = track["artist-credit"].as_array().unwrap().iter();
            names.map(|name| name["name"].as_str().unwrap()).collect()
        })
        .collect();
    assert_eq!(
        credits,
        [["The Ada Lane Tribute Band"], ["Ada Lane"]],
        "each track has the credit of its own song: {release}"
    );
    assert_eq!(release["release-group"]["title"], "First Light");
    let bare = port.ask(&path, &[], 200).await;
    for field in [
        "media",
        "artist-credit",
        "release-group",
        "tags",
        "aliases",
        "relations",
    ] {
        assert!(bare.get(field).is_none(), "{field}: {bare}");
    }
    let artist = port
        .ask(
            &format!("/ws/2/artist/{}", id(1)),
            &[("inc", "aliases+tags+url-rels+artist-rels+release-groups")],
            200,
        )
        .await;
    assert_eq!(
        artist["relations"][0]["url"]["resource"],
        "https://ada.example/"
    );
    assert_eq!(artist["tags"][0]["name"], "quiet", "{artist}");
    assert_eq!(
        ids(&artist["release-groups"]),
        [id(10), id(11), id(12)],
        "{artist}"
    );
    let song = port
        .ask(
            &format!("/ws/2/recording/{}", id(31)),
            &[("inc", "releases+media+isrcs")],
            200,
        )
        .await;
    assert_eq!(song["isrcs"][0], "QQAAA2600001");
    assert_eq!(song["releases"][0]["media"][0]["track-offset"], 1, "{song}");
    let code = port.ask("/ws/2/isrc/QQAAA2600001", &[], 200).await;
    assert_eq!(ids(&code["recordings"]), [id(31)], "{code}");

    // Browsing, by pages. Behind the last one the count stays.
    let by = id(1);
    let path = "/ws/2/release-group";
    let page = port
        .ask(
            path,
            &[
                ("artist", &by),
                ("type", "album|ep"),
                ("limit", "1"),
                ("offset", "1"),
            ],
            200,
        )
        .await;
    assert_eq!(ids(&page["release-groups"]), [id(11)], "{page}");
    assert_eq!(page["release-group-count"], 2);
    assert_eq!(page["release-group-offset"], 1);
    let behind = port
        .ask(path, &[("artist", &by), ("offset", "50")], 200)
        .await;
    assert_eq!(behind["release-group-count"], 3, "{behind}");
    assert_eq!(behind["release-groups"], serde_json::json!([]));
    for (name, n) in [
        ("artist", 1),
        ("release-group", 10),
        ("recording", 31),
        ("label", 40),
    ] {
        let page = port
            .ask("/ws/2/release", &[(name, &id(n)), ("inc", "media")], 200)
            .await;
        assert_eq!(ids(&page["releases"]), [id(20)], "{name}: {page}");
        assert_eq!(page["releases"][0]["media"][0]["track-count"], 2);
    }
    let songs = port.ask("/ws/2/recording", &[("artist", &by)], 200).await;
    assert_eq!(ids(&songs["recordings"]), [id(31)], "{songs}");
    assert_eq!(songs["recording-count"], 1, "{songs}");

    // What we do not have or do not understand is never an empty list.
    for (path, asked, code) in [
        ("/ws/2/artist", vec![("query", "nonsense:x")], 400),
        ("/ws/2/artist", vec![("query", "artist:\"open")], 400),
        ("/ws/2/artist", vec![], 400),
        (
            "/ws/2/artist",
            vec![("query", "ada"), ("limit", "many")],
            400,
        ),
        ("/ws/2/artist", vec![("query", "ada"), ("fmt", "xml")], 400),
        (
            "/ws/2/recording",
            vec![("artist", by.as_str()), ("inc", "releases")],
            400,
        ),
        ("/ws/2/release", vec![("area", by.as_str())], 400),
        ("/ws/2/artist/no-id", vec![], 400),
        ("/ws/2/isrc/short", vec![], 400),
        ("/ws/2/isrc/QQAAA2600009", vec![], 404),
        (
            "/ws/2/artist/00000000-0000-4000-8000-000000000099",
            vec![],
            404,
        ),
        (
            "/ws/2/release",
            vec![("artist", "00000000-0000-4000-8000-000000000099")],
            404,
        ),
        ("/ws/2/nothing", vec![("query", "ada")], 404),
        ("/v1/catalog", vec![], 404),
        ("/", vec![], 404),
    ] {
        let answer = port.ask(path, &asked, code).await;
        assert!(answer["error"].is_string(), "{path}: {answer}");
    }
    running.stop().await;
}
