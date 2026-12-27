//! The lists for a start page, from stand-ins for TMDB and ListenBrainz.

use axum::{Json, response::IntoResponse};
use serde_json::{Value, json};

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

const BAND: &str = "00000000-0000-4000-8000-000000000091";
const SHOW: &str = "00000000-0000-4000-8000-000000000096";
const FAN: &str = "00000000-0000-4000-8000-000000000092";
const NEW: &str = "00000000-0000-4000-8000-000000000093";
const REISSUE: &str = "00000000-0000-4000-8000-000000000094";
const COMING: &str = "00000000-0000-4000-8000-000000000095";

fn title(id: u32, name: &str) -> Value {
    json!({"id":id,"title":name,"release_date":"2026-02-03","overview":"","poster_path":"/p.jpg",
        "backdrop_path":null,"vote_average":7.5,"vote_count":12,"genre_ids":[18,99999]})
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn lists_are_read_ranked_and_open_to_everybody() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    stub.document(
        "/3/genre/movie/list",
        json!({"genres":[{"id":18,"name":"Drama"}]}),
    );
    stub.document("/3/genre/tv/list", json!({"genres":[]}));
    stub.document(
        "/3/trending/movie/week",
        json!({"results":[title(77, "Harbor"), title(78, "Lantern"), title(77, "Harbor")]}),
    );
    stub.document(
        "/3/trending/tv/week",
        json!({"results":[{"id":80,"name":"Night Ferry","vote_count":0,"vote_average":0.0},
            {"id":81,"name":"Unread"}]}),
    );
    stub.document("/3/movie/popular", json!({"results":[]}));
    stub.document(
        "/3/discover/movie",
        json!({"results":[title(79, "Old Mill")]}),
    );
    let today = db.sql("SELECT to_char(current_date,'YYYY-MM-DD')").await;
    let later = db.sql("SELECT to_char(current_date+9,'YYYY-MM-DD')").await;
    let release = move |id: &str, name: &str, date: &str, artist: &str| {
        json!({"release_group_mbid":id,"release_name":name,"release_date":date,
            "release_group_primary_type":"Album","artist_credit_name":"Somebody",
            "artist_mbids":[artist]})
    };
    let releases = json!({"payload":{"releases":[
        release(REISSUE, "Again", &today, BAND), release(NEW, "First Light", &today, FAN),
        release(COMING, "Next Year", &later, BAND)]}});
    stub.document("/1/explore/fresh-releases/", releases);
    stub.document(
        "/1/stats/sitewide/artists",
        json!({"payload":{"artists":[
            {"artist_mbid":FAN,"artist_name":"Few Fans","listen_count":900000},
            {"artist_mbid":BAND,"artist_name":"Known Band","listen_count":10}]}}),
    );
    stub.request_route("/1/popularity/artist", |_, _| {
        Json(json!([{"artist_mbid":FAN,"total_user_count":3},
            {"artist_mbid":BAND,"total_user_count":5000}]))
        .into_response()
    });
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone()),
        (
            "HEYA_METADATA_ENABLED",
            "charts,tmdb,listenbrainz".to_owned(),
        ),
    ]);
    service.cli(&["migrate"]).await;
    db.sql(&format!(
        "INSERT INTO heya.items(uuid,kind,title,date) VALUES
             ('{SHOW}','show','Night Ferry',NULL),
             ('{BAND}','artist','Known Band',NULL),('{REISSUE}','album','Again','1990-01-01');
         INSERT INTO heya.external_ids(item_id,kind,provider,value)
             SELECT id,kind,'musicbrainz',uuid::text FROM heya.items WHERE kind<>'show';
         INSERT INTO heya.external_ids(item_id,kind,provider,value)
             SELECT id,kind,p,v FROM heya.items,(VALUES('tmdb','80'),('tvdb','4080')) x(p,v)
             WHERE kind='show';
         INSERT INTO heya.shows(item_id,anime) SELECT id,true FROM heya.items WHERE kind='show';
         INSERT INTO heya.sources(provider,section,key,state,item_id,checked_at,changed_at)
             SELECT 'tmdb','tv','80','ready',id,now(),now() FROM heya.items WHERE kind='show';
         INSERT INTO heya.musicbrainz_records(item_id,sequence) SELECT id,1 FROM heya.items
             WHERE kind<>'show';"
    ))
    .await;
    let server = service.start("serve").await;
    let api = server.api();
    let empty = api.get("/v1/charts/movies/trending", 200).await;
    assert_eq!(empty.json()["items"], json!([]));
    // What is still being filled must not stay in a cache on the way.
    assert_eq!(empty.headers["cache-control"], "no-store");
    let lists = api.get("/v1/charts", 200).await;
    assert_eq!(lists.headers["cache-control"], "no-store");
    api.get("/v1/charts/movies/nonsense", 404).await;
    api.get("/v1/charts/movies/genre/18", 404).await;
    api.get("/v1/charts/movies/trending?limit=0", 400).await;

    let worker = service.start("worker").await;
    eventually("the lists", async || {
        let read = "SELECT count(*) FROM heya.charts WHERE fetched_at IS NOT NULL
             AND path IN ('movies/trending','movies/genre/18','albums/new','albums/upcoming',
                 'artists/popular','shows/trending')";
        (db.sql(read).await == "6").then_some(())
    })
    .await;
    let trending = api.get("/v1/charts/movies/trending?limit=1", 200).await;
    let kept = trending.headers["cache-control"].to_str().unwrap();
    assert!(kept.starts_with("public"), "{kept}");
    let trending = trending.json();
    assert_eq!(trending["next"], 1);
    let first = &trending["items"][0];
    assert_eq!(first["title"], "Harbor");
    assert_eq!(first["ids"], json!({"tmdb":"77"}));
    assert_eq!(first["genres"], json!(["Drama"]));
    assert_eq!(first["overview"], Value::Null);
    assert_eq!(first["poster"], "https://image.tmdb.org/t/p/w500/p.jpg");
    let titles = async |path: &str| {
        let answer = api.get(&format!("/v1/charts/{path}"), 200).await.json();
        let items = answer["items"].as_array().unwrap().clone();
        items
            .iter()
            .map(|item| item["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(titles("movies/trending").await, ["Harbor", "Lantern"]);
    // An empty answer is a fault, and the list stays as it was.
    assert!(titles("movies/popular").await.is_empty());
    // By listeners, not by plays. A new edition of an old album is not new.
    assert_eq!(titles("artists/popular").await, ["Known Band", "Few Fans"]);
    assert_eq!(titles("albums/new").await, ["First Light"]);
    assert_eq!(titles("albums/upcoming").await, ["Next Year"]);
    let artists = api.get("/v1/charts/artists/popular", 200).await.json();
    assert_eq!(artists["items"][0]["id"], BAND);
    assert_eq!(artists["items"][1]["id"], Value::Null);
    let shows = api.get("/v1/charts/shows/trending", 200).await.json();
    let known = &shows["items"][0];
    assert_eq!(known["id"], SHOW);
    assert_eq!(known["ids"], json!({"tmdb":"80","tvdb":"4080"}));
    assert_eq!(known["anime"], true);
    assert_eq!(known["rating"], Value::Null);
    assert_eq!(shows["items"][1]["anime"], Value::Null);
    let index = api.get("/v1/charts", 200).await.json();
    assert_eq!(index["charts"][0]["path"], "movies/trending");
    assert_eq!(index["genres"]["movies"][0]["name"], "Drama");
    // The titles at the top are asked for before somebody opens them.
    let asked = "SELECT count(*) FROM heya.sources
         WHERE provider='tmdb' AND section='movie' AND key IN ('77','78')";
    assert_eq!(db.sql(asked).await, "2");
    worker.stop().await;
    server.stop().await;
}
