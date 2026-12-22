use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use axum::{Json, response::IntoResponse};
use reqwest::{Method, StatusCode, Url, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Check, Movies, Postgres, Service, rows, text};

const MARKER: &str = "AQAA_MockEncodedChromaprint_12345678";
const DISCOVERY: &str = "/v1/discoveries";

pub(super) fn mbid(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn mb_path(kind: &str, id: usize) -> String {
    format!("/ws/2/{}/{}", kind.replace('_', "-"), mbid(id))
}

fn document(stub: &Movies, kind: &str, id: usize, mut doc: Value) {
    doc["id"] = json!(mbid(id));
    stub.document(&mb_path(kind, id), doc);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn music_editions_provider_sections_and_private_fingerprints() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    // Match the catalogue fixture's uncached image links. The harness still uses a temporary cwd.
    service
        .settings
        .insert("HEYA_METADATA_DATA_DIR", String::new());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "music-catalog"]).await;
    let running = service.start("serve").await;
    let worker = service.start("worker").await;
    let check = Check {
        service: &service,
        api: running.api(),
        token,
        stub: &stub,
        db: &db,
    };
    let movie = super::movies(&check).await;
    super::relationships(&check, &movie).await;
    let (artist, track) = music(&check).await;
    extras(&check, &artist, &track).await;
    fingerprints(&check, &track).await;
    super::pages::catalogue_layers(&pg, &check, &movie, &artist, &track).await;
    super::pages::local_lookups(&check, &artist).await;
    storefront_first(&check).await;
    worker.stop().await;
    running.stop().await;
}

pub(super) fn music_routes(stub: &Movies) {
    let artist = json!({"id":mbid(1),"name":"Ado"});
    let credits = json!([{"name":"Ado","artist":artist,"joinphrase":" feat. "},{"artist":{"id":mbid(2),"name":"A & B"},"joinphrase":""}]);
    let recording =
        json!({"id":mbid(7),"title":"One recording","length":222000,"artist-credit":credits});
    document(
        stub,
        "artist",
        1,
        json!({"name":"Ado","type":"Person","gender":"Female","country":"JP","area":{"name":"Japan"},
        "aliases":[{"locale":"ja","primary":true,"name":"アド"}],"annotation":"Synthetic biography",
        "relations":[{"type":"member of band","artist":{"id":mbid(2),"name":"A & B"}},
            {"url":{"resource":"https://music.apple.com/jp/artist/ado/5678"}},{"url":{"resource":"https://www.discogs.com/artist/8765-Ado"}},
            {"url":{"resource":"https://www.deezer.com/artist/2345"}}],
        "life-span":{"begin":"2002","ended":false},"sort-name":"Ado","release-groups":[{"id":mbid(3),"title":"Fixture"}]}),
    );
    document(
        stub,
        "release_group",
        3,
        json!({"title":"Fixture","rating":{"value":4,"votes-count":57},"primary-type":"Album","secondary-types":["Compilation"],"artist-credit":credits}),
    );
    for (n, title) in [
        (4, "Beloved Antichrist"),
        (5, "Beloved Antichrist (remaster)"),
    ] {
        let discs = (1..=3)
            .map(|d| {
                json!({"position":d,"track-count":17,"title":format!("Disc {d}"),"format":"CD",
            "tracks":[{"id":mbid(n*100+d),"position":1,"number":"1","recording":recording}]})
            })
            .collect::<Vec<_>>();
        document(
            stub,
            "release",
            n,
            json!({"title":title,"barcode":"727361383305","country":"XE","date":"2018-02-09","media":discs,
            "release-group":{"id":mbid(3),"title":"Fixture"},"label-info":[{"catalog-number":"27361 38330","label":{"id":mbid(10),"name":"Nuclear Blast"}}]}),
        );
    }
    document(
        stub,
        "recording",
        7,
        json!({"title":"One recording","length":222000,"isrcs":["SYNTH001"],"releases":[{"id":mbid(4),"title":"Beloved Antichrist"}],
        "artist-credit":credits,"relations":[{"type":"performance","work":{"id":mbid(8),"title":"Symphony No. 5"}}]}),
    );
    document(
        stub,
        "work",
        8,
        json!({"title":"Symphony No. 5","type":"Symphony","iswcs":["T-111"],"relations":[{"type":"parts","work":{"id":mbid(9),"title":"First movement"}}]}),
    );
    let release = mbid(4);
    stub.document(&format!("/release/{release}/"),json!({"release":format!("https://musicbrainz.org/release/{release}"),
        "images":[{"front":true,"image":format!("https://coverartarchive.org/release/{release}/1.jpg")}]}));
}

async fn record(check: &Check<'_>, id: &str) -> Value {
    check.get(&format!("/v1/catalog/{id}")).await["record"].take()
}

async fn music(check: &Check<'_>) -> (String, String) {
    check
        .db
        .sql("UPDATE provider_gate SET interval_ms=15 WHERE provider='musicbrainz'")
        .await;
    music_routes(check.stub);
    let fetch = async |kind: &str, id| check.fetch(kind, json!({"musicbrainz":mbid(id)})).await;
    let mut before = check.stub.paths();
    let artist = fetch("artist", 1).await;
    *before.entry(mb_path("artist", 1)).or_default() += 1;
    assert_eq!(check.stub.paths(), before);
    let a = record(check, &artist).await;
    assert_eq!(a["ids"]["deezer"], "2345");
    assert_eq!(a["date"], "2002");
    assert_eq!(a["counts"]["release_group"], 1);
    assert!(rows(&a["aliases"]).contains(&json!("アド")));
    assert_eq!(a["overview"], "Synthetic biography");
    assert_eq!(a["detail"]["data"]["ended"], false);
    for (key, value) in [
        ("category", "Person"),
        ("gender", "Female"),
        ("area", "Japan"),
        ("country", "JP"),
    ] {
        assert_eq!(a["detail"]["data"][key], value);
    }
    assert_eq!(a["counts"]["url"], 3);
    assert_eq!(a["counts"]["artist"], 1);
    assert_eq!(
        check
            .get(&format!("/v1/catalog/{artist}/links?relation=artist"))
            .await["links"][0]["role"],
        "member of band"
    );
    let group = fetch("release_group", 3).await;
    assert_eq!(
        record(check, &group).await["ratings"][0]["scale"].as_f64(),
        Some(5.0)
    );
    let edition = fetch("release", 4).await;
    let remaster = fetch("release", 5).await;
    assert_eq!(BTreeSet::from([&group, &edition, &remaster]).len(), 3);
    let links = check
        .get(&format!("/v1/catalog/{edition}/links?relation=track"))
        .await;
    let links = rows(&links["links"]);
    assert_eq!(
        links
            .iter()
            .map(|row| row["medium"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        links
            .iter()
            .map(|row| text(&row["external_ids"]["track"]))
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    assert_eq!(links[0]["credits"][0]["join_phrase"], " feat. ");
    assert_eq!(links[0]["credits"][1]["name"], "A & B");
    assert_eq!(check.stub.count(&mb_path("recording", 7)), 0);
    let track = fetch("recording", 7).await;
    assert!(links.iter().all(|row| row["entity_id"] == track));
    assert_eq!(
        check
            .get(&format!("/v1/catalog/{remaster}/links?relation=track"))
            .await["links"][0]["entity_id"],
        track
    );
    let work = fetch("work", 8).await;
    assert_eq!(
        check
            .get(&format!("/v1/catalog/{track}/links?relation=work"))
            .await["links"][0]["entity_id"],
        work
    );
    assert_eq!(record(check, &work).await["detail"]["kind"], "work");
    check
        .ensure(
            &format!("/v1/catalog/{edition}/ensure?section=artwork"),
            "ready",
        )
        .await;
    assert_eq!(
        record(check, &edition).await["artwork"][0]["category"],
        "front"
    );
    assert_eq!(check.stub.count(&mb_path("release", 4)), 1);
    (artist, track)
}

async fn extras(check: &Check<'_>, artist: &str, track: &str) {
    let path = format!("/v1/catalog/{artist}");
    for (route, body) in [
        (
            "/artist/2345",
            json!({"id":2345,"name":"Ado","picture_xl":"https://example.test/artist.jpg","nb_fan":5700}),
        ),
        (
            "/artist/2345/albums",
            json!({"data":[{"id":909,"title":"Digital edition","release_date":"2026-03-01","artist":{"id":2345}}]}),
        ),
        (
            "/album/909",
            json!({"id":909,"title":"Digital edition","upc":"0123456","tracks":{"data":[{"id":101,"title":"Unlinked recording","duration":222}]}}),
        ),
        (
            "/artist/2345/top",
            json!({"data":[{"id":101,"title":"Unlinked recording","duration":222}]}),
        ),
        (
            "/artist/2345/related",
            json!({"data":[{"id":87,"name":"Unrelated artist"}]}),
        ),
        (
            "/lookup",
            json!({"results":[{"wrapperType":"artist","artistId":5678,"artistName":"Ado"},
            {"wrapperType":"collection","artistId":5678,"collectionId":900,"collectionName":"Digital edition (All Video Version)","releaseDate":"2026-03-02T00:00:00Z","artworkUrl100":"https://is1-ssl.mzstatic.com/image/100x100bb.jpg"}]}),
        ),
        (
            "/artists/8765",
            json!({"id":8765,"name":"Ado","namevariations":["An alias"]}),
        ),
        (
            "/2.0/",
            json!({"artist":{"mbid":mbid(1),"stats":{"listeners":"10394"},"tags":{"tag":[{"name":"pop"}]}}}),
        ),
    ] {
        check.stub.document(route, body);
    }
    for section in [
        "deezer",
        "discography",
        "top_tracks",
        "similar",
        "apple",
        "discogs",
        "lastfm",
    ] {
        check
            .ensure(&format!("{path}/ensure?section={section}"), "ready")
            .await;
    }
    let saved = check.get(&path).await;
    let result = &saved["record"];
    assert_eq!(result["artwork"][0]["source"], "deezer");
    assert!(rows(&result["genres"]).contains(&json!("pop")));
    assert_eq!(
        result["metrics"]["lastfm.listeners"].as_f64(),
        Some(10394.0)
    );
    assert_eq!(result["metrics"]["deezer.fans"].as_f64(), Some(5700.0));
    assert_eq!(result["metrics"].as_object().unwrap().len(), 2);
    assert_eq!(result["counts"]["top_track"], 1);
    assert_eq!(result["counts"]["similar"], 1);
    assert_eq!(result["detail"]["data"]["country"], "JP");
    assert!(rows(&result["aliases"]).contains(&json!("An alias")));
    let stores = check
        .get(&format!("{path}/links?relation=store_release"))
        .await;
    let stores = rows(&stores["links"]);
    assert_eq!(stores.len(), 2);
    assert_ne!(stores[0]["entity_id"], stores[1]["entity_id"]);
    assert_eq!(check.stub.count("/album/909"), 0);
    assert_eq!(check.stub.count("/track/101"), 0);
    let digital = check.fetch("release", json!({"deezer":"909"})).await;
    assert_eq!(
        stores.iter().find(|row| row["source"] == "deezer").unwrap()["entity_id"],
        digital
    );
    assert_eq!(record(check, &digital).await["counts"]["store_track"], 1);
    check.db.sql("UPDATE source_record SET fresh_until=now() WHERE provider='deezer' AND external='2345'").await;
    check
        .stub
        .document("/artist/2345", json!({"id":123,"name":"Wrong"}));
    check
        .ensure(&format!("{path}/ensure?section=deezer"), "failed")
        .await;
    assert_eq!(check.get(&path).await, saved);
    assert_eq!(check.stub.count(&mb_path("artist", 1)), 1);
    check.stub.json_route("/api/get",|url| {
        let q=url.query_pairs().collect::<BTreeMap<_,_>>();
        assert_eq!(q["artist_name"],"Ado feat. A & B");
        assert_eq!(q["duration"],"222");
        json!({"id":601,"albumName":"Beloved Antichrist","trackName":"One recording","artistName":"Ado feat. A & B","instrumental":false,"duration":222,
            "plainLyrics":"Sample placeholder","syncedLyrics":"[00:00]Sample placeholder"})
    });
    check
        .ensure(
            &format!("/v1/catalog/{track}/ensure?section=lyrics"),
            "ready",
        )
        .await;
    let lyrics = record(check, track).await["lyrics"].take();
    assert_eq!(lyrics["id"], "601");
    assert_eq!(text(&lyrics["synced_sha256"]).len(), 64);
    assert_ne!(lyrics["plain_sha256"], lyrics["synced_sha256"]);
    assert!(
        !check
            .db
            .sql("SELECT document FROM source_record WHERE provider='lrclib'")
            .await
            .contains("placeholder")
    );
}

fn acoustid(stub: &Movies, valid: bool) {
    stub.request_route("/v2/lookup",move |parts,body| {
        assert_eq!(parts.method,Method::POST);
        for header in [header::AUTHORIZATION.as_str(),"acoustid-app-key","acoustid-user-key"] {
            assert!(!parts.headers.contains_key(header));
        }
        let query=Url::parse(&format!("http://fixture/?{}",std::str::from_utf8(body).unwrap())).unwrap();
        let q=query.query_pairs().collect::<BTreeMap<_,_>>();
        assert_eq!(q.len(),3);
        assert_eq!(q["meta"],"recordings releasegroups");
        assert_eq!(q["duration"],"222");
        assert_eq!(q["fingerprint"],MARKER);
        let reply=if valid {json!({"status":"ok","results":[
            {"score":0.65,"recordings":[{"id":mbid(22),"title":"Maybe"}]},
            {"score":1,"recordings":[{"id":mbid(7),"title":"One recording","duration":222.0,"artists":[{"name":"Ado"}],
                "releasegroups":[{"id":mbid(3),"title":"Fixture","type":"Album"}]}]},
            {"score":0.9,"recordings":[{"id":mbid(7),"title":"Duplicate"}]}
        ]})} else {json!({"status":"invalid"})};
        Json(reply).into_response()
    });
}

fn acoustid_refuses(stub: &Movies) {
    stub.request_route("/v2/lookup", |_, _| {
        let reply = json!({"status":"error","error":{"code":6,"message":"invalid user API key"}});
        (StatusCode::BAD_REQUEST, Json(reply)).into_response()
    });
}

// Submit one durable intent, expecting `code`, and wait for its saved outcome.
async fn lookup(check: &Check<'_>, intent: &Value, code: u16) -> Value {
    let first = check.post("/v1/lookups/fingerprint", intent, code).await;
    let path = format!("/v1/lookups/{}", text(&first["request_id"]));
    for _ in 0..600 {
        let result = check.get(&path).await;
        if result["state"] != "pending" {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("fingerprint lookup did not settle");
}

fn intent(payload: &Value) -> Value {
    json!({"key":Uuid::new_v4(),"input":payload})
}

// A missing or refused key is a failure with its own code, never a miss, and
// the same audio is answered once the operator fixes the key.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn fingerprint_keys_are_not_misses_and_can_be_fixed() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    // Without a fixture origin or keys the worker disables AcoustID before
    // it sends anything. This database holds no other provider work.
    let mut bare = Service::metadata(db.url());
    bare.settings
        .insert("HEYA_METADATA_DATA_DIR", String::new());
    bare.cli(&["migrate"]).await;
    let token = bare.cli(&["client", "add", "fingerprint-keys"]).await;
    let running = bare.start("serve").await;
    let check = Check {
        service: &bare,
        api: running.api(),
        token,
        stub: &stub,
        db: &db,
    };
    let payload = json!({"duration":222,"fingerprint":MARKER});
    let unconfigured = bare.start("worker").await;
    let first = intent(&payload);
    let failed = lookup(&check, &first, 202).await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error_code"], "provider_disabled");
    unconfigured.stop().await;

    let mut fixed = Service::metadata(db.url());
    fixed
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    fixed
        .settings
        .insert("HEYA_METADATA_DATA_DIR", String::new());
    let worker = fixed.start("worker").await;
    acoustid_refuses(&stub);
    let second = intent(&payload);
    let refused = lookup(&check, &second, 202).await;
    assert_eq!(refused["state"], "failed");
    assert_eq!(refused["error_code"], "credentials_rejected");
    assert_eq!(stub.count("/v2/lookup"), 1);
    // Saved outcomes replay for their own intent. New intents wait for the operator.
    assert_eq!(lookup(&check, &first, 200).await, failed);
    assert_eq!(lookup(&check, &second, 200).await, refused);
    let paused = check
        .post("/v1/lookups/fingerprint", &intent(&payload), 503)
        .await;
    assert_eq!(paused["code"], "provider_paused");
    assert_eq!(stub.count("/v2/lookup"), 1);

    bare.cli(&["provider", "resume", "--source", "acoustid"])
        .await;
    acoustid(&stub, true);
    let answered = lookup(&check, &intent(&payload), 202).await;
    assert_eq!(answered["state"], "needs_selection");
    assert_eq!(
        answered["candidates"][0]["recording"]["duration_ms"],
        222000
    );
    assert_eq!(stub.count("/v2/lookup"), 2);
    worker.stop().await;
    running.stop().await;
}

async fn fingerprints(check: &Check<'_>, track: &str) {
    acoustid(check.stub, true);
    let path = "/v1/fingerprints";
    let payload = json!({"duration":222,"fingerprint":MARKER});
    check
        .post(
            path,
            &json!({"duration":10,"fingerprint":"bad format here!!!"}),
            400,
        )
        .await;
    let head = check.db.sql("SELECT head FROM stream").await;
    check
        .wait(&check.post(path, &payload, 202).await, "ready")
        .await;
    let found = check.post(path, &payload, 200).await;
    assert_eq!(found["state"], "needs_selection");
    assert_eq!(rows(&found["candidates"]).len(), 2);
    assert_eq!(found["candidates"][0]["title"], "Ado — One recording");
    let evidence = json!({"score":1.0,"duration_ms":222000,"title":"One recording","artists":["Ado"],
        "release_groups":[{"id":mbid(3),"title":"Fixture","primary_type":"Album","secondary_types":[]}]});
    assert_eq!(found["candidates"][0]["recording"], evidence);
    // A durable lookup of the cached source saves the evidence in its receipt.
    let durable = intent(&payload);
    let answered = lookup(check, &durable, 200).await;
    assert_eq!(answered["state"], "needs_selection");
    assert_eq!(answered["candidates"][0]["recording"], evidence);
    assert_eq!(lookup(check, &durable, 200).await, answered);
    // Rows cached before the evidence existed still answer, without a refetch.
    check
        .db
        .sql(
            "UPDATE source_record SET document=(SELECT jsonb_agg(c - 'recording' ORDER BY i)
             FROM jsonb_array_elements(document) WITH ORDINALITY x(c,i))
             WHERE provider='acoustid' AND state='ready'",
        )
        .await;
    let old = check.post(path, &payload, 200).await;
    assert_eq!(old["candidates"][0]["title"], "Ado — One recording");
    assert!(old["candidates"][0].get("recording").is_none());
    let old = lookup(check, &intent(&payload), 200).await;
    assert_eq!(old["state"], "needs_selection");
    assert!(old["candidates"][0].get("recording").is_none());
    assert_eq!(check.db.sql("SELECT head FROM stream").await, head);
    let candidate = &found["candidates"][0]["candidate"];
    let private = json!({"candidate":candidate});
    let other = Check {
        service: check.service,
        api: check.api.clone(),
        token: check.service.cli(&["client", "add", "fingerprints"]).await,
        stub: check.stub,
        db: check.db,
    };
    other.post("/v1/resolutions", &private, 404).await;
    assert_eq!(
        check.post("/v1/resolutions", &private, 200).await["entity_id"],
        track
    );
    let intent = json!({"key":Uuid::new_v4(),"evidence":{"kind":"recording","ids":{}},"sections":[],"candidate":candidate});
    other.post("/v1/lookups", &intent, 404).await;
    assert_eq!(
        check.post("/v1/lookups", &intent, 200).await["entity_id"],
        track
    );
    assert_eq!(check.stub.count("/v2/lookup"), 1);
    assert_eq!(check.stub.count(&mb_path("recording", 7)), 1);
    let inputs = "SELECT count(*) FROM fingerprint_input";
    assert_eq!(check.db.sql(inputs).await, "0");
    for query in [
        "SELECT external,document FROM source_record WHERE provider='acoustid'",
        "SELECT args FROM river_job",
    ] {
        assert!(!check.db.sql(query).await.contains(MARKER));
    }
    acoustid(check.stub, false);
    other
        .wait(&other.post(path, &payload, 202).await, "failed")
        .await;
    other.post(path, &payload, 409).await;
    let failures = check.service.json(&["catalog", "failures"]).await;
    let generation = rows(&failures)
        .iter()
        .find(|row| row["provider"] == "acoustid")
        .unwrap();
    check
        .service
        .cli(&["catalog", "allow-resubmit", text(&generation["generation"])])
        .await;
    acoustid(check.stub, true);
    other
        .wait(&other.post(path, &payload, 202).await, "ready")
        .await;
    assert_ne!(
        &other.post(path, &payload, 200).await["candidates"][0]["candidate"],
        candidate
    );
    assert_eq!(check.db.sql(inputs).await, "0");
}

fn storefront_routes(stub: &Movies, deezer: u32, apple: u32, id: usize) {
    stub.document(
        &format!("/artist/{deezer}"),
        json!({"id":deezer,"name":"First store","nb_fan":123}),
    );
    stub.document("/lookup",json!({"results":[{"wrapperType":"artist","artistId":apple,"artistName":"Other store"},
        {"wrapperType":"collection","artistId":apple,"collectionId":apple+100,"collectionName":"Original album"}]}));
    document(
        stub,
        "artist",
        id,
        json!({"name":"Official Artist","type":"Person","relations":[
            {"type":"streaming","url":{"resource":format!("https://www.deezer.com/artist/{deezer}")}},
            {"type":"streaming","url":{"resource":format!("https://music.apple.com/jp/artist/{apple}")}}
        ]}),
    );
}

async fn storefront_first(check: &Check<'_>) {
    check
        .db
        .sql("UPDATE provider_gate SET interval_ms=15 WHERE provider IN ('apple','deezer')")
        .await;
    storefront_routes(check.stub, 7701, 7702, 7703);
    let original = check.fetch("artist", json!({"apple":"7702"})).await;
    check.stub.document("/track/7704",json!({"id":7704,"title":"Recording","duration":222,"artist":{"id":7701,"name":"Other store"},
        "contributors":[{"id":7701,"name":"Other store"},{"id":7722,"name":"Guest","role":"Featured"}]}));
    let track = check.fetch("recording", json!({"deezer":"7704"})).await;
    let path = format!("/v1/catalog/{original}");
    let before = check.get(&path).await;
    let credits = format!("/v1/catalog/{track}/links?relation=artist_credit");
    let prior = check.get(&credits).await["links"][0]["entity_id"].take();
    assert_ne!(prior, original);
    assert_eq!(
        check
            .fetch("artist", json!({"musicbrainz":mbid(7703),"apple":"7702"}))
            .await,
        original
    );
    let after = check.get(&path).await;
    assert!(after["revision"].as_u64().unwrap() > before["revision"].as_u64().unwrap());
    let rec = &after["record"];
    assert_eq!(
        rec["ids"],
        json!({"apple":"7702","deezer":"7701","musicbrainz":mbid(7703)})
    );
    assert_eq!(rec["title"], "Official Artist");
    assert_eq!(rec["counts"]["store_release"], 1);
    assert!(rows(&rec["aliases"]).contains(&json!("Other store")));
    let listing = check.get(&credits).await;
    let links = rows(&listing["links"]);
    assert_eq!(
        links
            .iter()
            .map(|row| text(&row["title"]))
            .collect::<Vec<_>>(),
        ["Other store", "Guest"]
    );
    assert_eq!(links[0]["entity_id"], original);
    check.stub.document("/lookup",json!({"results":[{"wrapperType":"track","trackId":7705,"trackName":"Recording","trackTimeMillis":221500,"artistId":7702,"artistName":"First store"}]}));
    let other = check.fetch("recording", json!({"apple":"7705"})).await;
    let matching = check.get(&format!("/v1/catalog/{track}/recordings")).await;
    assert_eq!(rows(&matching).len(), 1);
    assert_eq!(matching[0]["id"], other);
    assert_eq!(matching[0]["confidence"], 80);
    let prior = Uuid::parse_str(text(&prior)).unwrap();
    assert_eq!(
        check
            .db
            .sql(&format!("SELECT redirect FROM entity WHERE id='{prior}'"))
            .await,
        original
    );
    storefront_routes(check.stub, 7711, 7712, 7713);
    let apple = check.fetch("artist", json!({"apple":"7712"})).await;
    let deezer = check.fetch("artist", json!({"deezer":"7711"})).await;
    assert_ne!(apple, deezer);
    let conflicting = check
        .post(
            DISCOVERY,
            &json!({"kind":"artist","ids":{"musicbrainz":mbid(7713)}}),
            202,
        )
        .await;
    assert_eq!(
        check.wait(&conflicting, "failed").await["error_code"],
        "identity_conflict"
    );
    assert_eq!(record(check, &apple).await["ids"], json!({"apple":"7712"}));
    assert_eq!(
        record(check, &deezer).await["ids"],
        json!({"deezer":"7711"})
    );
    storefront_routes(check.stub, 7731, 7732, 7733);
    let original = check.fetch("artist", json!({"deezer":"7731"})).await;
    assert_eq!(
        check
            .fetch("artist", json!({"musicbrainz":mbid(7733)}))
            .await,
        original
    );
    assert_eq!(
        record(check, &original).await["metrics"]["deezer.fans"].as_f64(),
        Some(123.0)
    );
    storefront_routes(check.stub, 7741, 7742, 7743);
    let false_bridge = check
        .post(
            DISCOVERY,
            &json!({"kind":"artist","ids":{"deezer":"7731","musicbrainz":mbid(7743)}}),
            200,
        )
        .await;
    assert_eq!(false_bridge["state"], "needs_selection");
    assert_eq!(
        record(check, &original).await["ids"]["musicbrainz"],
        mbid(7733)
    );
}
