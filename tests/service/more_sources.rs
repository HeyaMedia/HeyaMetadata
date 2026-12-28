use std::sync::{Arc, Mutex};

use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Json},
};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service, eventually};

const PAGE: &str = "/api/v1/json/123/artist-mb.php";

fn uuid(n: u32) -> String {
    format!("11111111-2222-4333-8444-{n:012}")
}

fn artist(n: u32) -> Value {
    let picture = format!("https://r2.theaudiodb.com/images/media/artist/{n}.jpg");
    json!({"artists":[{"idArtist":n.to_string(),"strArtist":format!("Artist {n}"),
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
    fixture.request_route(PAGE, move |parts, _| {
        let query = parts.uri.query().unwrap_or_default();
        let n: u32 = query[query.len() - 12..].parse().unwrap();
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
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service
        .settings
        .insert("HEYA_METADATA_ONLY", "audiodb".into());
    service.cli(&["migrate"]).await;
    for n in 1..=9 {
        db.sql(&format!(
            "WITH i AS (INSERT INTO heya.items(uuid,kind,title) VALUES('{}','artist','Artist {n}') RETURNING id)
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
    assert_eq!(db.sql(kept).await, "5 the list artists is gone");
    let rest = "SELECT reason||' '||round(extract(epoch FROM next_start_at-now())/3600) FROM heya.providers WHERE provider='audiodb'";
    assert_eq!(db.sql(rest).await, "answers_changed 6");

    // Nothing is sent now, until a try is due. Three good ones open it.
    let before = fixture.count(PAGE);
    ask(&db, 6..=9).await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(fixture.count(PAGE), before);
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

    // Read again without a request, and taken out as a whole.
    db.sql("UPDATE heya.source_records SET members=1").await;
    let before = fixture.count(PAGE);
    service.cli(&["sources", "read", "audiodb"]).await;
    assert_eq!(db.sql(records).await, "1 4");
    assert_eq!(fixture.count(PAGE), before);
    service.cli(&["sources", "remove", "audiodb"]).await;
    let left = "SELECT (SELECT count(*) FROM heya.sources WHERE provider='audiodb')
        +(SELECT count(*) FROM heya.source_records)+(SELECT count(*) FROM heya.answers)
        +(SELECT count(*) FROM heya.refused_answers)+(SELECT count(*) FROM heya.source_reads)";
    assert_eq!(db.sql(left).await, "0");
}
