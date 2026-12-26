//! The MusicBrainz API from our own copy: the requests that a client sends, on
//! a port of its own.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU16, Ordering},
};

use serde_json::{Value, json};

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

/// An answer with what a cache reads of it.
struct Answer {
    code: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_public_musicbrainz_api_can_be_cached_and_has_limits() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    service
        .settings
        .insert("HEYA_METADATA_MUSICBRAINZ_PUBLIC", "true".into());
    let running = service.start("serve").await;
    let origin = running.api().origin().to_owned();
    // Without automatic decoding, to see what is sent.
    let client = reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .build()
        .unwrap();
    let ask = async |path: &str, headers: &[(&str, &str)]| {
        let mut request = client.get(format!("{origin}{path}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = request.send().await.unwrap();
        Answer {
            code: answer.status().as_u16(),
            headers: answer.headers().clone(),
            body: answer.bytes().await.unwrap().to_vec(),
        }
    };
    const NEVER: &str = "private, no-store";

    // While our copy is not complete, nothing is final.
    let early = ask(&format!("/ws/2/artist/{}", id(1)), &[]).await;
    assert_eq!((early.code, early.header("cache-control")), (503, NEVER));
    assert_eq!(early.header("retry-after"), "2");
    db.sql(TREE).await;
    super::support::eventually("the copy", async || {
        let answer = ask(&format!("/ws/2/artist/{}", id(1)), &[]).await;
        (answer.code == 200).then_some(())
    })
    .await;

    // A good answer: an hour at the edge, with a tag that needs no new answer.
    let path = format!("/ws/2/release/{}?inc=recordings+artist-credits", id(20));
    let plain = ask(&path, &[]).await;
    assert_eq!(plain.code, 200);
    let kept = plain.header("cache-control");
    assert!(
        kept.starts_with("public, max-age=300") && !kept.contains("s-maxage"),
        "{kept}"
    );
    let edge = plain.header("cdn-cache-control");
    assert!(
        edge.starts_with("public, max-age=3600") && edge.contains("stale-if-error"),
        "{edge}"
    );
    assert_eq!(plain.header("x-robots-tag"), "noindex");
    assert_eq!(
        plain.header("link"),
        "",
        "core data is in the public domain"
    );
    let tag = plain.header("etag").to_owned();
    let same = ask(&path, &[("if-none-match", &tag)]).await;
    assert_eq!((same.code, same.body.len()), (304, 0));
    assert_eq!(same.header("etag"), tag);
    assert_eq!(same.header("cache-control"), kept);
    // Compressed for who takes it, and only that makes a difference to caches.
    for way in ["zstd", "br"] {
        let answer = ask(&path, &[("accept-encoding", way)]).await;
        assert_eq!(answer.header("content-encoding"), way);
    }
    let zipped = ask(&path, &[("accept-encoding", "gzip")]).await;
    assert_eq!(zipped.header("content-encoding"), "gzip");
    assert!(zipped.body.len() < plain.body.len());
    let vary = |answer: &Answer| -> Vec<String> {
        let all = answer.headers.get_all("vary").iter();
        all.map(|value| value.to_str().unwrap().to_lowercase())
            .collect()
    };
    assert_eq!(vary(&zipped), ["accept-encoding"]);
    let xml = ask(&path, &[("accept", "application/xml, text/html")]).await;
    assert_eq!(xml.header("content-type"), "application/json");
    assert_eq!(xml.body, plain.body);
    let tagged = ask(&format!("/ws/2/artist/{}?inc=tags", id(1)), &[]).await;
    assert!(
        tagged.header("link").contains("by-nc-sa"),
        "tags have a licence"
    );
    // A new packet changes the tag.
    db.sql("INSERT INTO musicbrainz_updates(sequence,snapshot,applied_at) VALUES (2,false,now()+interval '1 minute')")
        .await;
    super::support::eventually("the new tag", async || {
        let answer = ask(&path, &[("if-none-match", &tag)]).await;
        (answer.code == 200 && answer.header("etag") != tag).then_some(())
    })
    .await;

    // Errors: some for minutes, also for a browser, and none for longer.
    let html = [("accept", "text/html")];
    let gone = ask(&format!("/ws/2/artist/{}", id(99)), &html).await;
    assert_eq!(
        (gone.code, gone.header("content-type")),
        (404, "application/json")
    );
    assert_eq!(gone.header("cache-control"), "public, max-age=60");
    let wrong = ask("/ws/2/artist?query=nonsense:x", &[]).await;
    assert_eq!(
        (wrong.code, wrong.header("cache-control")),
        (400, "public, max-age=300")
    );
    let format = ask("/ws/2/artist?query=ada&fmt=xml", &[]).await;
    assert_eq!(format.code, 400);
    for path in [
        "/missing",
        "/images/none",
        "/v1/changes",
        "/health/ready",
        "/stats",
    ] {
        assert_eq!(
            ask(path, &[]).await.header("cache-control"),
            NEVER,
            "{path}"
        );
    }
    let rules = ask("/robots.txt", &[]).await;
    assert!(
        String::from_utf8(rules.body)
            .unwrap()
            .contains("Disallow: /ws/\n")
    );
    let docs = ask("/openapi.json", &[]).await;
    let again = ask("/openapi.json", &[("if-none-match", docs.header("etag"))]).await;
    assert_eq!((again.code, again.body.len()), (304, 0));

    // Too many searches of one visitor. The proxy names the visitors. What a
    // visitor has already costs nothing.
    let from = |n: u8| [("x-forwarded-for", format!("203.0.113.{n}"))];
    let search = "/ws/2/artist?query=ada";
    let mut last = 200;
    let mut tag = String::new();
    for _ in 0..61 {
        let [(name, address)] = from(7);
        let answer = ask(search, &[(name, &address)]).await;
        last = answer.code;
        if last == 200 {
            tag = answer.header("etag").to_owned();
        } else {
            assert_eq!(answer.header("cache-control"), NEVER);
            let wait: u64 = answer.header("retry-after").parse().unwrap();
            assert!((1..=61).contains(&wait), "{wait}");
        }
    }
    assert_eq!(last, 429);
    let [(name, address)] = from(7);
    let kept = ask(search, &[(name, &address), ("if-none-match", &tag)]).await;
    assert_eq!(kept.code, 304);
    let [(name, address)] = from(8);
    assert_eq!(ask(search, &[(name, &address)]).await.code, 200);
    running.stop().await;
}

/// Stands in for Cloudflare: it keeps what it is asked to flush, and answers
/// with the status that it is told.
struct Edge {
    address: String,
    asked: Arc<Mutex<Vec<Value>>>,
    status: Arc<AtomicU16>,
}

impl Edge {
    async fn start() -> Self {
        let asked = Arc::<Mutex<Vec<Value>>>::default();
        let status = Arc::new(AtomicU16::new(200));
        let (book, code) = (asked.clone(), status.clone());
        let app = axum::Router::new().route(
            "/zones/zone/purge_cache",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: String| async move {
                    assert_eq!(headers["authorization"], "Bearer flush-secret");
                    let code = code.load(Ordering::Relaxed);
                    if code == 200 {
                        book.lock()
                            .unwrap()
                            .push(serde_json::from_str(&body).unwrap());
                    }
                    (
                        axum::http::StatusCode::from_u16(code).unwrap(),
                        json!({"success": code == 200, "errors": []}).to_string(),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            asked,
            status,
        }
    }

    /// Everything named under `what` since the last call.
    fn named(&self, what: &str) -> Vec<String> {
        let mut named: Vec<String> = Vec::new();
        self.asked.lock().unwrap().retain(|body| {
            let list = body[what].as_array();
            let list = list.into_iter().flatten();
            let before = named.len();
            named.extend(list.map(|one| one.as_str().unwrap().to_owned()));
            named.len() == before
        });
        named.sort();
        named
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_answer_stays_at_the_edge_until_a_record_in_it_changes() {
    let edge = Edge::start().await;
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(TREE).await;
    for (name, value) in [
        ("HEYA_METADATA_MUSICBRAINZ_PUBLIC", "true"),
        ("HEYA_METADATA_WORKER", "true"),
        ("HEYA_METADATA_CLOUDFLARE_ZONE", "zone"),
        ("HEYA_METADATA_CLOUDFLARE_PURGE_TOKEN", "flush-secret"),
        ("HEYA_METADATA_CLOUDFLARE_API", edge.address.as_str()),
        ("HEYA_METADATA_PUBLIC_URL", "https://metadata.test"),
    ] {
        service.settings.insert(name, value.into());
    }
    let running = service.start("serve").await;
    let api = running.api();
    let held = async |path: &str| {
        let answer = api.get(path, 200).await;
        answer.headers["cdn-cache-control"]
            .to_str()
            .unwrap()
            .contains("max-age=31536000")
    };
    // A version that is new here flushes everything, once.
    super::support::eventually("the flush for a new version", async || {
        let mut asked = edge.asked.lock().unwrap();
        let all = json!({"purge_everything": true});
        let before = asked.len();
        asked.retain(|body| *body != all);
        (asked.len() + 1 == before).then_some(())
    })
    .await;
    let artist = format!("/ws/2/artist/{}", id(1));
    let release = format!("/ws/2/release/{}?inc=recordings+artist-credits", id(20));
    super::support::eventually("a flush at work", async || {
        held(&artist).await.then_some(())
    })
    .await;
    assert!(held(&release).await);
    // A new record can belong into a search, so that one holds for a short time.
    assert!(!held("/ws/2/artist?query=ada").await);
    // Pages for the operator are never held, and a call without a proxy is one.
    // A crawler starts no lookup that would change the page again.
    let page = api
        .request(reqwest::Method::GET, &format!("/catalog/{}", id(1)), None)
        .header("x-forwarded-for", "203.0.113.9")
        .header("user-agent", "Googlebot/2.1");
    let page = api.send(page, 200).await;
    let tag = page.headers["cache-tag"].to_str().unwrap().to_owned();
    assert!(
        page.headers["cdn-cache-control"]
            .to_str()
            .unwrap()
            .contains("max-age=604800"),
        "a page"
    );
    let own = |path: &str| format!("https://metadata.test{path}");

    // The change of a release is one of its artist too, but not of others.
    let change = format!("INSERT INTO edge_changes(item_uuid) VALUES ('{}')", id(20));
    db.sql(&change).await;
    let files = super::support::eventually("the flush", async || {
        let files = edge.named("files");
        (!files.is_empty()).then_some(files)
    })
    .await;
    assert!(files.contains(&own(&release)), "{files:?}");
    // Requests that name tags leave 30 seconds apart, and the flush for the new
    // version counts as one.
    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    let tags = super::support::eventually("the flush by tag", async || {
        let tags = edge.named("tags");
        (!tags.is_empty()).then_some(tags)
    })
    .await;
    assert!(tags.contains(&tag), "{tags:?}");
    assert!(!files.iter().any(|file| file.contains("query=")));

    // An answer from before the change can still arrive there after the flush,
    // so what was given out lately is flushed a second time.
    assert_eq!(db.sql("SELECT count(*) FROM edge_changes").await, "1");
    db.sql("UPDATE edge_changes SET passed_at=passed_at-interval '3 minutes'")
        .await;
    let files = super::support::eventually("the second flush", async || {
        let files = edge.named("files");
        (!files.is_empty()).then_some(files)
    })
    .await;
    assert!(files.contains(&own(&release)), "{files:?}");
    super::support::eventually("the end of the change", async || {
        (db.sql("SELECT count(*) FROM edge_changes").await == "0").then_some(())
    })
    .await;

    // A change of the catalogue comes from its own list.
    held(&artist).await;
    db.sql(&format!(
        "WITH n AS (UPDATE service SET last_change=last_change+1 RETURNING last_change)
         INSERT INTO changes(id,item_uuid,action) SELECT last_change,'{}','changed' FROM n",
        id(1)
    ))
    .await;
    super::support::eventually("the flush of the artist", async || {
        edge.named("files").contains(&own(&artist)).then_some(())
    })
    .await;

    // When Cloudflare refuses for long, answers hold for a short time again,
    // and what waits is not forgotten.
    edge.status.store(500, Ordering::Relaxed);
    db.sql(&change).await;
    super::support::eventually("a refusal", async || {
        running
            .log()
            .contains("could not flush the edge")
            .then_some(())
    })
    .await;
    assert!(!running.log().contains("flush-secret"));
    db.sql(
        "UPDATE edge_answers SET flush_at=now()-interval '11 minutes' WHERE flush_at IS NOT NULL",
    )
    .await;
    super::support::eventually("short times", async || (!held(&artist).await).then_some(())).await;
    assert_ne!(
        db.sql("SELECT count(*) FROM edge_answers WHERE flush_at IS NOT NULL")
            .await,
        "0"
    );
    running.stop().await;
}
