use std::sync::{Arc, Mutex};

use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Json},
};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

fn page(n: u32) -> String {
    format!("/api/v2/json/lookup/artist_mb/{}", uuid(n))
}

fn asked(fixture: &Movies) -> usize {
    (1..=9).map(|n| fixture.count(&page(n))).sum()
}

fn uuid(n: u32) -> String {
    format!("11111111-2222-4333-8444-{n:012}")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn artist_videos_keep_versions_and_separate_search_candidates() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let id = uuid(1);
    let song = uuid(2);
    let clip = uuid(3);
    let live = uuid(4);
    let track = format!("/api/v2/json/lookup/track_mb/{song}");
    fixture.request_route(&track, move |parts, _| {
        assert_eq!(parts.headers["x-api-key"], "made-up");
        Json(
            json!({"lookup":[{"idTrack":"9","strTrack":"Harbor","strAlbum":"Pier",
            "intTrackNumber":"1","intDuration":"213000","intScore":"0","intScoreVotes":"0",
            "strGenre":"Indie","strStyle":null,"strMood":null,"strTheme":null,
            "strDescriptionEN":null,"strTrackThumb":null,"strTrackLyrics":null,
            "strMusicVidDirector":"Director One","strMusicVid":"https://youtu.be/aaaaaaaaaaa",
            "strMusicBrainzID":uuid(2)}]}),
        )
        .into_response()
    });
    fixture.request_route("/api/v2/search", |_, _| {
        Json(
            json!([{"id":91,"artistName":"The Boats","trackName":"Harbor","albumName":"Pier",
            "duration":213,"instrumental":false,"hasPlainLyrics":true,"hasSyncedLyrics":true,
            "hasWordSync":false}]),
        )
        .into_response()
    });
    fixture.request_route("/n/boats", |parts, _| {
        assert!(!parts.headers.contains_key("imvdb-app-key"));
        r#"<html><p class="entityId"><strong>ID:</strong> 5682</p></html>"#.into_response()
    });
    fixture.request_route("/api/v1/entity/5682", |parts, _| {
        assert_eq!(parts.headers["imvdb-app-key"], "made-up");
        Json(json!({"id":5682,"slug":"boats","artist_videos":{"videos":[
            {"id":9,"song_title":"Harbor","year":2024,"artists":[{"name":"The Boats","slug":"boats"}],
              "sources":[{"source":"youtube","source_data":"aaaaaaaaaaa"}]},
            {"id":10,"song_title":"Harbor","artists":[{"name":"The Boats","slug":"boats"}]},
            {"id":11,"song_title":"Harbor","artists":[{"name":"The Boats","slug":"different"}]},
            {"id":12,"song_title":"Harbor","artists":[{"name":"Elsewhere"}]}
        ]},"featured_artist_videos":{"videos":[
            {"id":13,"song_title":"Pier","version_name":"Live","artists":[{"name":"Elsewhere"}]}
        ]}})).into_response()
    });
    fixture.request_route("/youtube/v3/search", |parts, _| {
        assert_eq!(parts.headers["x-goog-api-key"], "made-up");
        Json(json!({"items":[
            {"id":{"videoId":"aaaaaaaaaaa"},"snippet":{"title":"Harbor","channelId":"UC1"}},
            {"id":{"videoId":"bbbbbbbbbbb"},"snippet":{"title":"Harbor (lyric video)","channelId":"UC2"}}
        ]})).into_response()
    });
    let mut service = Service::metadata(db.url());
    for (name, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "audiodb,imvdb,youtube,lrclib".into()),
        (
            "HEYA_METADATA_ENABLED",
            "audiodb,imvdb,youtube,lrclib".into(),
        ),
        ("HEYA_METADATA_AUDIODB_KEY", "made-up".into()),
        ("HEYA_METADATA_IMVDB_KEY", "made-up".into()),
    ] {
        service.settings.insert(name, value);
    }
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "SET search_path=heya,public;
         INSERT INTO items(uuid,kind,title) VALUES ('{id}','artist','The Boats'),
           ('{song}','song','Harbor'),('{clip}','song','Harbor'),('{live}','song','Harbor');
         INSERT INTO artists(item_id) SELECT id FROM items WHERE uuid='{id}';
         INSERT INTO artist_credits(id) VALUES(88);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
           SELECT 88,id,0,title FROM items WHERE uuid='{id}';
         INSERT INTO songs(item_id,artist_credit_id,is_video,length_ms)
           SELECT id,88,uuid<>'{song}',213000 FROM items WHERE uuid IN ('{song}','{clip}','{live}');
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items
           WHERE uuid IN ('{id}','{song}','{clip}','{live}');
         INSERT INTO musicbrainz_updates(sequence,snapshot) VALUES(1,true);
         INSERT INTO websites(item_id,provider,type,url)
           SELECT id,'musicbrainz','other databases','https://imvdb.com/n/boats' FROM items WHERE uuid='{id}';
         INSERT INTO websites(item_id,provider,type,url)
           SELECT id,'musicbrainz','streaming','https://youtu.be/aaaaaaaaaaa' FROM items WHERE uuid='{clip}'"
    )).await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    let api = server.api();
    let path = format!("/v1/artists/{id}/music-videos");
    let first = api.read_json(&path, 200).await;
    assert_eq!(first["confirmed"], 2, "{first}");
    assert_eq!(fixture.count("/youtube/v3/search"), 0);
    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='imvdb'")
        .await;
    api.get(&path, 200).await;
    assert_eq!(fixture.count("/n/boats"), 0);
    api.get(&format!("/v1/catalog/{id}"), 200).await;
    is(
        &db,
        "linked artist credits",
        "SELECT count(*) FROM heya.source_music_videos",
        "4",
    )
    .await;
    assert_eq!(fixture.count("/youtube/v3/search"), 0);
    let feed = api.read_json("/stats/activity", 200).await;
    assert!(feed["jobs"].as_array().unwrap().iter().any(|job| {
        job["provider"] == "imvdb" && job["entity_id"] == id && job["title"] == "The Boats"
    }));
    let public = api
        .send(
            api.request(axum::http::Method::GET, "/stats/activity", None)
                .header(axum::http::header::HOST, "invalid.example"),
            200,
        )
        .await;
    assert!(!public.text().contains("The Boats"));
    assert!(!public.text().contains(&id));
    api.get(&format!("/v1/catalog/{id}"), 200).await;
    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='audiodb'")
        .await;
    service.cli(&["sources", "videos", &id, "--youtube"]).await;
    is(
        &db,
        "stored videos",
        "SELECT count(*) FROM heya.source_music_videos",
        "7",
    )
    .await;
    let all = api.read_json(&path, 200).await;
    assert_eq!(all["confirmed"], 4, "{all}");
    assert_eq!(all["videos"][3]["featured"], true);
    assert_eq!(all["videos"][3]["version"], "Live");
    assert_eq!(all["candidates"], 2, "{all}");
    let works = all["videos"].as_array().unwrap();
    let merged = works
        .iter()
        .find(|v| v["id"] == format!("musicbrainz:{clip}"))
        .unwrap();
    assert_eq!(merged["sources"].as_array().unwrap().len(), 4, "{all}");
    assert!(
        merged["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["song"] == song && s["director"] == "Director One")
    );
    let second = api
        .read_json(&format!("{path}?offset=2&limit=1"), 200)
        .await;
    assert_eq!(second["next"], 3);
    assert_eq!(second["videos"][0], works[2]);
    let tab = format!("/catalog/{id}?tab=videos");
    let page = api.get(&tab, 200).await;
    assert!(page.text().contains("Catalogue <small>4</small>"));
    assert!(page.text().contains("Unverified <small>2</small>"));
    assert!(page.text().contains("Directed by Director One"));
    assert!(page.text().contains("Live · Featured artist"));
    assert!(page.text().contains("i.ytimg.com/vi/aaaaaaaaaaa/"));
    assert!(!page.text().contains("bbbbbbbbbbb"));
    let suggestions = api.get(&format!("{tab}&relation=candidates"), 200).await;
    assert!(suggestions.text().contains("i.ytimg.com/vi/bbbbbbbbbbb/"));
    assert!(!suggestions.text().contains("Directed by Director One"));
    let filtered = api.get(&format!("{tab}&video_q=director"), 200).await;
    assert!(filtered.text().contains("1 result for"));
    assert!(!filtered.text().contains("Live · Featured artist"));
    service.cli(&["sources", "videos", &id, "--youtube"]).await;
    assert_eq!(fixture.count("/n/boats"), 1);
    assert_eq!(fixture.count("/api/v1/entity/5682"), 1);
    assert_eq!(fixture.count("/youtube/v3/search"), 1);
    assert_eq!(fixture.count(&track), 1);
    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='lrclib'")
        .await;
    let song_path = format!("/v1/catalog/{song}");
    api.get(&song_path, 200).await;
    is(
        &db,
        "available formats",
        "SELECT count(*) FROM heya.source_lyric_formats WHERE plain AND synced AND NOT word_sync",
        "1",
    )
    .await;
    let song_data = api.read_json(&song_path, 200).await;
    assert_eq!(song_data["record"]["lyrics"]["id"], "91", "{song_data}");
    assert_eq!(song_data["record"]["lyrics"]["has_synced"], true);
    let page = api.get(&format!("/catalog/{song}"), 200).await;
    assert!(page.text().contains("Line timing · #91"));
    assert_eq!(fixture.count("/api/v2/search"), 1);
    let stats = api.read_json("/stats", 200).await;
    let lrc = stats["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "lrclib")
        .unwrap();
    assert_eq!(lrc["matches_today"], 1);
    assert_eq!(lrc["starts_today"], 1);
    assert!(lrc["last_success"].is_string());
    db.sql(
        "UPDATE heya.source_records SET read_at=now()-interval '31 days' WHERE provider='youtube'",
    )
    .await;
    assert_eq!(api.read_json(&path, 200).await["candidates"], 1);
    let old = api
        .read_json(&format!("/v1/artists/{id}/videos"), 200)
        .await;
    assert_eq!(old["videos"].as_array().unwrap().len(), 1);
    worker.stop().await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_large_album_queue_leaves_turns_for_due_artists_and_songs() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    for (name, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "audiodb".into()),
        ("HEYA_METADATA_AUDIODB_KEY", "made-up".into()),
    ] {
        service.settings.insert(name, value);
    }
    service.cli(&["migrate"]).await;
    db.sql("INSERT INTO heya.providers(provider,interval_ms,slots) VALUES('audiodb',10,1)")
        .await;
    let order = Arc::new(Mutex::new(Vec::new()));
    for n in 1..=12 {
        let (section, resource, delay) = match n {
            1 => ("artist", "artist_mb", "1 hour"),
            2 => ("artist", "artist_mb", "0 seconds"),
            3 => ("song", "track_mb", "0 seconds"),
            _ => ("album", "album_mb", "-1 day"),
        };
        let calls = order.clone();
        let id = uuid(n);
        let path = format!("/api/v2/json/lookup/{resource}/{id}");
        fixture.request_route(&path, move |_, _| {
            calls.lock().unwrap().push(section);
            Json(json!({"lookup":[]})).into_response()
        });
        db.sql(&format!(
            "WITH i AS (INSERT INTO heya.items(uuid,kind,title)
                VALUES('{id}','{section}','Harbor {n}') RETURNING id)
             INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM i;
             INSERT INTO heya.sources(provider,section,key,state,retry_at)
                VALUES('audiodb','{section}','{id}','waiting',now()+interval '{delay}')"
        ))
        .await;
    }
    let server = service.start("serve").await;
    let stats = server.api().read_json("/stats", 200).await;
    let audio = stats["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "audiodb")
        .unwrap();
    assert_eq!(audio["pending"], 12);
    assert_eq!(audio["deferred"], 1);
    assert_eq!(audio["due"][0]["kind"], "album");
    assert_eq!(audio["due"][0]["count"], 9);
    assert!(audio["due"][0]["oldest_seconds"].as_i64().unwrap() >= 86400);
    assert_eq!(audio["due"][1]["kind"], "artist");
    assert_eq!(audio["due"][1]["count"], 1);
    assert_eq!(audio["due"][2]["kind"], "song");
    assert!(!audio.to_string().contains(&uuid(1)));
    server.stop().await;
    let worker = service.start("worker").await;
    is(
        &db,
        "processed only the due requests",
        "SELECT count(*) FROM heya.sources WHERE provider='audiodb' AND state='missing'",
        "11",
    )
    .await;
    worker.stop().await;
    assert_eq!(fixture.count(&page(1)), 0);
    let order = order.lock().unwrap();
    assert_eq!(order.len(), 11);
    assert_eq!(order[0], "artist");
    assert_eq!(order[4], "song");
    assert_eq!(order.iter().filter(|s| **s == "album").count(), 9);
}

fn artist(n: u32) -> Value {
    let picture = format!("https://r2.theaudiodb.com/images/media/artist/{n}.jpg");
    json!({"lookup":[{"idArtist":n.to_string(),"strArtist":format!("Artist {n}"),
        "strArtistAlternate":null,"strLabel":null,"intFormedYear":"1996","intBornYear":null,
        "intDiedYear":null,"strStyle":"Rock","strGenre":"Indie","strMood":"Happy",
        "strWebsite":"","strFacebook":"","strBiography":"Four friends.","intMembers":"4",
        "strCountry":"Aarhus","strCountryCode":"DK","strArtistThumb":picture,
        "strArtistWideThumb":null,"strArtistLogo":null,"strArtistClearart":null,
        "strArtistCutout":null,"strArtistBanner":null,"strArtistFanart":picture,
        "strArtistFanart2":null,"strArtistFanart3":null,"strArtistFanart4":null,
        "strMusicBrainzID":uuid(n)}]})
}

#[derive(Clone, Copy, PartialEq)]
enum Mood {
    Well,
    Changed,
    Robot,
}

/// Queue the record of these artists again.
async fn ask(db: &Database<'_>, numbers: std::ops::RangeInclusive<u32>) {
    for n in numbers {
        db.sql(&format!(
            "INSERT INTO heya.sources(provider,section,key,state,retry_at)
             VALUES('audiodb','artist','{}','waiting',now())
             ON CONFLICT(provider,section,key,language_id)
               DO UPDATE SET state='waiting',attempts=0,retry_at=now()",
            uuid(n)
        ))
        .await;
    }
}

async fn is(db: &Database<'_>, what: &str, sql: &str, wanted: &str) {
    let mut last = String::new();
    for _ in 0..200 {
        last = db.sql(sql).await;
        if last == wanted {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{what} is {last:?}, not {wanted:?}");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_source_whose_answers_change_closes_itself_and_keeps_what_it_had() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mood = Arc::new(Mutex::new(Mood::Well));
    let now = mood.clone();
    for n in 1..=9 {
        let now = now.clone();
        fixture.request_route(&page(n), move |parts, _| {
            assert_eq!(parts.headers["x-api-key"], "made-up");
            match *now.lock().unwrap() {
                Mood::Well => Json(artist(n)).into_response(),
                Mood::Changed => Json(json!({"people":[{"name":"Artist"}]})).into_response(),
                Mood::Robot => (
                    StatusCode::OK,
                    Html("<html><title>Client Challenge</title></html>"),
                )
                    .into_response(),
            }
        });
    }
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service
        .settings
        .insert("HEYA_METADATA_ONLY", "audiodb".into());
    service
        .settings
        .insert("HEYA_METADATA_AUDIODB_KEY", "made-up".into());
    service.cli(&["migrate"]).await;
    for n in 1..=9 {
        db.sql(&format!(
            "WITH i AS (INSERT INTO heya.items(uuid,kind,title) VALUES('{}','artist','Artist {n}') RETURNING id),
             a AS (INSERT INTO heya.artists(item_id) SELECT id FROM i)
             INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM i",
            uuid(n)
        ))
        .await;
    }
    db.sql("INSERT INTO heya.providers(provider,interval_ms,slots) VALUES('audiodb',10,1)")
        .await;
    let worker = service.start("worker").await;

    // It is kept, and the item does not know of it.
    ask(&db, 1..=5).await;
    let records =
        "SELECT count(*)||' '||max(members) FROM heya.source_records WHERE matched_by='id'";
    is(&db, "the first records", records, "5 4").await;
    let linked =
        "SELECT count(*) FROM heya.sources WHERE provider='audiodb' AND item_id IS NOT NULL";
    assert_eq!(db.sql(linked).await, "0");

    // Four changed answers are refused. The fifth closes the source.
    *mood.lock().unwrap() = Mood::Changed;
    ask(&db, 1..=4).await;
    let failed = "SELECT count(*) FROM heya.sources WHERE error='invalid_response'";
    is(&db, "the refused answers", failed, "4").await;
    let closed =
        "SELECT coalesce(closed_for,'open') FROM heya.source_rules WHERE provider='audiodb'";
    assert_eq!(db.sql(closed).await, "open");
    ask(&db, 5..=5).await;
    is(&db, "the source", closed, "answers_changed").await;
    assert_eq!(db.sql(records).await, "5 4", "what it had stays");
    let kept = "SELECT count(*)||' '||max(reason) FROM heya.refused_answers";
    assert_eq!(db.sql(kept).await, "5 the list lookup is gone");
    let rest = "SELECT reason||' '||round(extract(epoch FROM next_start_at-now())/3600) FROM heya.providers WHERE provider='audiodb'";
    assert_eq!(db.sql(rest).await, "answers_changed 6");

    // Nothing is sent now, until a try is due. Three good ones open it.
    let before = asked(&fixture);
    ask(&db, 6..=9).await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(asked(&fixture), before);
    *mood.lock().unwrap() = Mood::Well;
    let wake = "UPDATE heya.providers SET next_start_at=now() WHERE provider='audiodb'";
    let tries = "SELECT good_tries FROM heya.source_rules WHERE provider='audiodb'";
    for n in ["1", "2"] {
        db.sql(wake).await;
        is(&db, "the good tries", tries, n).await;
    }
    db.sql(wake).await;
    is(&db, "the source", closed, "open").await;
    is(&db, "all records", records, "9 4").await;

    // A robot check closes at once, for a day.
    *mood.lock().unwrap() = Mood::Robot;
    ask(&db, 1..=1).await;
    is(&db, "the source", closed, "robot_check").await;
    assert_eq!(db.sql(rest).await, "robot_check 24");

    // The status page says why.
    let server = service.start("serve").await;
    eventually("the reason on the status page", async || {
        let page = server.api().get("/status", 200).await;
        page.text().contains("Closed · robot check").then_some(())
    })
    .await;
    worker.stop().await;

    // What is past its days goes, answers included. The rest stays.
    db.sql("UPDATE heya.source_rules SET keep_days=7").await;
    db.sql(
        "UPDATE heya.source_records SET read_at=now()-interval '8 days' WHERE external_id<>'9';
         UPDATE heya.answers SET received_at=now()-interval '8 days' WHERE source_id IN
           (SELECT source_id FROM heya.source_records WHERE external_id<>'9')",
    )
    .await;
    let worker = service.start("worker").await;
    is(&db, "what is left", records, "1 4").await;
    let answers = "SELECT count(*) FROM heya.answers";
    assert_eq!(db.sql(answers).await, "1");
    worker.stop().await;

    // Shown, it fills the gaps and stays behind what is there.
    db.sql(&format!(
        "INSERT INTO heya.terms(family,code,name) VALUES('language','da','Danish') ON CONFLICT DO NOTHING;
         WITH i AS (SELECT id FROM heya.items WHERE uuid='{0}'),
         a AS (INSERT INTO heya.artwork(item_id,provider,type,url)
           SELECT id,'fanart','hdmusiclogo','https://assets.fanart.tv/logo.png' FROM i RETURNING id)
         INSERT INTO heya.descriptions(item_id,provider,type,language_id,text)
           SELECT i.id,'lastfm','biography',(SELECT id FROM heya.terms WHERE family='language' AND code='da'),'Fire venner.' FROM i;
         UPDATE heya.items SET image_id=(SELECT max(id) FROM heya.artwork),
           overview_id=(SELECT max(id) FROM heya.descriptions) WHERE uuid='{0}'",
        uuid(9)
    ))
    .await;
    service.cli(&["sources", "show", "audiodb"]).await;
    let shown = "SELECT (SELECT string_agg(type,',' ORDER BY position) FROM heya.artwork WHERE provider='audiodb')
        ||' '||(SELECT string_agg(g.type||':'||g.name,',' ORDER BY i.position) FROM heya.item_genres i JOIN heya.genres g ON g.id=i.genre_id WHERE i.provider='audiodb')
        ||' '||(SELECT text FROM heya.descriptions WHERE provider='audiodb')";
    assert_eq!(
        db.sql(shown).await,
        "artistthumb genre:Indie,mood:Happy Four friends."
    );
    let front = format!(
        "SELECT d.provider||' '||a.provider FROM heya.items i JOIN heya.descriptions d ON d.id=i.overview_id
         JOIN heya.artwork a ON a.id=i.image_id WHERE i.uuid='{}'",
        uuid(9)
    );
    assert_eq!(db.sql(&front).await, "lastfm fanart");
    let page = server
        .api()
        .get(&format!("/catalog/{}", uuid(9)), 200)
        .await;
    assert!(
        page.text()
            .contains("Text from <a href=\"https://www.theaudiodb.com/artist/9\"")
    );
    assert!(page.text().contains("<dt>Mood</dt><dd>Happy</dd>"));
    // A text that names no language stays before one in the reader's.
    db.sql(&format!(
        "INSERT INTO heya.descriptions(item_id,provider,type,text)
         SELECT id,'discogs','biography','Four friends from a harbor town.' FROM heya.items WHERE uuid='{}'",
        uuid(9)
    ))
    .await;
    let page = server
        .api()
        .get(&format!("/catalog/{}?look=1", uuid(9)), 200)
        .await;
    assert!(page.text().contains("from a harbor town"));
    assert!(!page.text().contains("Text from <a"));
    service.cli(&["sources", "hide", "audiodb"]).await;
    let public = "SELECT (SELECT count(*) FROM heya.artwork WHERE provider='audiodb')
        +(SELECT count(*) FROM heya.descriptions WHERE provider='audiodb')
        +(SELECT count(*) FROM heya.item_genres WHERE provider='audiodb')";
    assert_eq!(db.sql(public).await, "0");
    assert_eq!(db.sql(&front).await, "discogs fanart");

    // Read again without a request, and taken out as a whole.
    db.sql("UPDATE heya.source_records SET members=1").await;
    let before = asked(&fixture);
    service.cli(&["sources", "read", "audiodb"]).await;
    assert_eq!(db.sql(records).await, "1 4");
    assert_eq!(asked(&fixture), before);
    service.cli(&["sources", "remove", "audiodb"]).await;
    let left = "SELECT (SELECT count(*) FROM heya.sources WHERE provider='audiodb')
        +(SELECT count(*) FROM heya.source_records)+(SELECT count(*) FROM heya.answers)
        +(SELECT count(*) FROM heya.refused_answers)+(SELECT count(*) FROM heya.source_reads)";
    assert_eq!(db.sql(left).await, "0");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_artist_that_musicbrainz_links_to_discogs_is_asked_for_there() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql("INSERT INTO heya.providers(provider,interval_ms,slots) VALUES('lastfm',1100,1) ON CONFLICT DO NOTHING").await;
    // The second one's address belongs to another record, the third has two.
    for (n, addresses) in [(1, vec![101]), (2, vec![102]), (3, vec![103, 104])] {
        db.sql(&format!(
            "WITH i AS (INSERT INTO heya.items(uuid,kind,title) VALUES('{0}','artist','Artist {n}') RETURNING id),
             a AS (INSERT INTO heya.artists(item_id) SELECT id FROM i),
             m AS (INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM i),
             e AS (INSERT INTO heya.external_ids(item_id,kind,provider,value) SELECT id,'artist','musicbrainz','{0}' FROM i)
             INSERT INTO heya.sources(provider,section,key,item_id,state,changed_at,checked_at)
               SELECT 'fanart','artist','{0}',id,'ready',now(),now() FROM i",
            uuid(n)
        ))
        .await;
        for address in addresses {
            db.sql(&format!(
                "INSERT INTO heya.websites(item_id,provider,type,url)
                 SELECT id,'musicbrainz','discogs','https://www.discogs.com/artist/{address}'
                 FROM heya.items WHERE uuid='{}'",
                uuid(n)
            ))
            .await;
        }
    }
    db.sql(
        "WITH i AS (INSERT INTO heya.items(kind,title) VALUES('artist','Another') RETURNING id)
         INSERT INTO heya.external_ids(item_id,kind,provider,value) SELECT id,'artist','discogs','102' FROM i",
    )
    .await;
    service.cli(&["catalog", "enrich"]).await;
    let asked = "SELECT string_agg(key,',') FROM heya.sources WHERE provider='discogs'";
    assert_eq!(db.sql(asked).await, "101");
    // Last.fm is only asked where nobody else can still bring a text.
    let last =
        "SELECT count(*)||' '||bool_or(key LIKE '%1') FROM heya.sources WHERE provider='lastfm'";
    assert_eq!(db.sql(last).await, "2 false");
}

/// setlist.fm allows a short while of keeping. So it is asked when somebody
/// opens the artist, and what it said shows only as long as its rule allows.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn concerts_are_asked_for_when_somebody_opens_the_artist() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let id = uuid(1);
    let page: &'static str = format!("/rest/1.0/artist/{id}/setlists").leak();
    let concert = |key: &str, day: &str| {
        json!({"id":key,"eventDate":day,
            "artist":{"mbid":uuid(1),"name":"The Paper Boats",
                "url":"https://www.setlist.fm/setlists/the-paper-boats-1.html"},
            "venue":{"name":"Harbour Hall","city":{"name":"Aarhus",
                "country":{"code":"DK","name":"Denmark"}}},
            "sets":{"set":[{"song":[{"name":"Low Water"}]}]},
            "url":format!("https://www.setlist.fm/setlist/the-paper-boats/2024/{key}.html")})
    };
    let answer = json!({"type":"setlists","itemsPerPage":20,"page":1,"total":2,
        "setlist":[concert("63de4613","22-08-2024"),concert("63de4614","23-08-2024")]});
    fixture.request_route(page, move |_, _| Json(answer.clone()).into_response());
    let mut service = Service::metadata(db.url());
    for (key, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "setlistfm".into()),
        ("HEYA_METADATA_SETLISTFM_KEY", "made-up".into()),
    ] {
        service.settings.insert(key, value);
    }
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "WITH i AS (INSERT INTO heya.items(uuid,kind,title) VALUES('{id}','artist','The Paper Boats') RETURNING id),
         a AS (INSERT INTO heya.artists(item_id) SELECT id FROM i)
         INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM i",
    ))
    .await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    let api = server.api();
    let path = format!("/v1/artists/{id}/concerts");

    // Nobody has said that it may show, so nobody asks it.
    let nothing = api.read_json(&path, 200).await;
    assert_eq!(nothing["reading"], false);
    assert_eq!(fixture.count(page), 0);

    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='setlistfm'")
        .await;
    let first = api.read_json(&path, 200).await;
    assert_eq!(first["reading"], true, "{first}");
    let read = eventually("the concerts", async || {
        let now = api.read_json(&path, 200).await;
        (now["reading"] == false).then_some(now)
    })
    .await;
    assert_eq!(read["sources"][0]["name"], "setlist.fm");
    assert_eq!(read["past"][0]["day"], "2024-08-23", "{read}");
    assert_eq!(read["past"][0]["id"], "63de4614");
    assert_eq!(read["past"][1]["songs"][0]["title"], "Low Water");
    assert_eq!(read["coming"], json!([]));
    assert_eq!(fixture.count(page), 1, "it is not asked again so soon");

    // A shorter period counts at once.
    db.sql(
        "UPDATE heya.source_rules SET keep_days=2 WHERE provider='setlistfm';
         UPDATE heya.source_records SET read_at=now()-interval '50 hours'",
    )
    .await;
    let late = api.read_json(&path, 200).await;
    assert_eq!(late["past"], json!([]));
    assert_eq!(late["sources"], json!([]));
    worker.stop().await;
    server.stop().await;
}

/// A paper's feed is read ahead, and a story shows with an artist only when
/// nobody else of the name has albums.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn news_show_with_the_only_artist_of_a_name() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let today = db
        .sql("SELECT to_char(now() AT TIME ZONE 'UTC','Dy, DD Mon YYYY HH24:MI:SS \"+0000\"')")
        .await;
    fixture.request_route("/feed", move |_, _| {
        let item = |n: i32, title: &str, tag: &str| {
            format!(
                "<item><title>{title}</title><link>https://stereogum.com/{n}/</link>
                 <pubDate>{}</pubDate><category>{tag}</category></item>",
                today
            )
        };
        format!(
            "<rss><channel>{}{}{}{}{}{}</channel></rss>",
            item(1, "Paper Boats Share A Song", "Paper Boats"),
            item(2, "Low Harbour Announce A Tour", "Low Harbour"),
            item(4, "Night Ferry Are Back", "Night Ferry"),
            item(6, "Who Plays At Small Fest", "Small Fest"),
            item(7, "A Record On The Tin Chart", "Tin Chart"),
            item(8, "Old Quay Sing Again", "Old Quay")
        )
        .into_response()
    });
    let mut service = Service::metadata(db.url());
    for (key, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "music_news".into()),
    ] {
        service.settings.insert(key, value);
    }
    service.cli(&["migrate"]).await;
    // The albums that each has.
    for (n, name, albums) in [
        (1, "Paper Boats", 2),
        (2, "Low Harbour", 10),
        (3, "Low Harbour", 1),
        (4, "Night Ferry", 10),
        (5, "Night Ferry", 0),
        (6, "Small Fest", 1),
        (7, "Tin Chart", 10),
        (8, "Old Quay", 20),
    ] {
        db.sql(&format!(
            "WITH i AS (INSERT INTO heya.items(uuid,kind,title) VALUES('{}','artist','{name}') RETURNING id),
             a AS (INSERT INTO heya.artists(item_id) SELECT id FROM i RETURNING item_id),
             m AS (INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM i),
             c AS (INSERT INTO heya.artist_credits SELECT FROM i RETURNING id),
             n AS (INSERT INTO heya.artist_credit_names(artist_credit_id,artist_id,position,name)
               SELECT c.id,a.item_id,0,'{name}' FROM c,a),
             b AS (INSERT INTO heya.items(uuid,kind,title)
               SELECT gen_random_uuid(),'album','Album '||g FROM generate_series(1,{albums}) g RETURNING id)
             INSERT INTO heya.albums(item_id,artist_credit_id) SELECT b.id,c.id FROM b,c",
            uuid(n)
        ))
        .await;
    }
    // A paper and a stage with the names of artists.
    db.sql(
        "INSERT INTO heya.items(uuid,kind,title)
         VALUES(gen_random_uuid(),'label','Tin Chart'),(gen_random_uuid(),'place','Old Quay')",
    )
    .await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    let api = server.api();
    eventually("the news", async || {
        (db.sql("SELECT count(*) FROM heya.source_news").await == "6").then_some(())
    })
    .await;
    let path = |n| format!("/v1/artists/{}/news", uuid(n));
    let hidden = api.read_json(&path(1), 200).await;
    assert_eq!(
        hidden["stories"],
        json!([]),
        "nobody has said that it may show"
    );
    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='music_news'")
        .await;
    let read = api.read_json(&path(1), 200).await;
    assert_eq!(read["stories"][0]["title"], "Paper Boats Share A Song");
    assert_eq!(read["stories"][0]["paper"], "Stereogum");
    let page = api
        .get(&format!("/catalog/{}?tab=news", uuid(1)), 200)
        .await;
    assert!(page.text().contains("Paper Boats Share A Song"));
    assert!(page.text().contains("https://stereogum.com/1/"));
    assert!(!page.text().contains("Low Harbour Announce A Tour"));
    let known = api.read_json(&path(4), 200).await;
    assert_eq!(known["stories"][0]["title"], "Night Ferry Are Back");
    for unclear in [2, 3, 5, 6, 7] {
        let none = api.read_json(&path(unclear), 200).await;
        assert_eq!(none["stories"], json!([]), "{unclear}");
    }
    worker.stop().await;
    // The next reading takes a wrong artist away and keeps the right one.
    db.sql(&format!(
        "INSERT INTO heya.source_news_items SELECT n.id,i.id FROM heya.source_news n,heya.items i
         WHERE n.title LIKE 'Paper Boats%' AND i.uuid='{}'",
        uuid(6)
    ))
    .await;
    db.sql(
        "UPDATE heya.sources SET checked_at=now()-interval '4 hours' WHERE provider='music_news'",
    )
    .await;
    let worker = service.start("worker").await;
    eventually("the wrong artist to go", async || {
        let left = "SELECT string_agg(i.title,',' ORDER BY i.title) FROM heya.source_news_items l
                    JOIN heya.items i ON i.id=l.item_id";
        (db.sql(left).await == "Night Ferry,Old Quay,Paper Boats").then_some(())
    })
    .await;
    worker.stop().await;
    server.stop().await;
}
