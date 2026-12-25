use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::support::{Database, Postgres, Service};

/// Keep an answer about the show, as if the provider had just given it.
async fn answer(db: &Database<'_>, provider: &str, section: &str, key: &str, body: Value) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(body.to_string().as_bytes()).unwrap();
    let body = hex::encode(gzip.finish().unwrap());
    db.sql(&format!(
        "WITH s AS (INSERT INTO heya.sources(item_id,provider,section,key,state)
            VALUES(1,'{provider}','{section}','{key}','ready') RETURNING id)
         INSERT INTO heya.answers(source_id,checksum,body)
         SELECT id,sha256('{body}'),decode('{body}','hex') FROM s"
    ))
    .await;
}

/// TVmaze's portrait shows where TMDB has none, and TMDB's replaces it.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_portrait_of_tvmaze_fills_the_gap_until_tmdb_has_one() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO heya.items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(1,'show','A Show');
         INSERT INTO heya.external_ids(item_id,kind,provider,value)
         VALUES(1,'show','tmdb','70'),(1,'show','tvmaze','7')",
    )
    .await;
    let tmdb = async |late: Value| {
        db.sql("DELETE FROM heya.sources WHERE provider='tmdb'")
            .await;
        let cast = json!([
            {"id": 1, "name": "Ann Lee", "roles": [{"character": "One"}], "profile_path": "/ann.jpg", "order": 0},
            {"id": 2, "name": "Bo Ray", "roles": [{"character": "Two"}], "profile_path": late, "order": 1},
        ]);
        let body =
            json!({"id": 70, "name": "A Show", "aggregate_credits": {"cast": cast, "crew": []}});
        answer(&db, "tmdb", "tv", "70", body).await;
        service.cli(&["reparse", "--provider", "tmdb"]).await;
    };
    let shown = "SELECT string_agg(i.title||' '||coalesce(a.provider||' '||a.url,'none'),', '
                   ORDER BY i.title)
         FROM heya.items i LEFT JOIN heya.artwork a ON a.id=i.image_id WHERE i.kind='person'";
    tmdb(Value::Null).await;
    assert_eq!(db.sql(shown).await, "Ann Lee tmdb /ann.jpg, Bo Ray none");

    // The two are known at TVmaze too, as after the entries of one were joined.
    db.sql(
        "INSERT INTO heya.external_ids(item_id,kind,provider,value)
         SELECT id,'person','tvmaze',CASE title WHEN 'Ann Lee' THEN '8' ELSE '5' END
         FROM heya.items WHERE kind='person'",
    )
    .await;
    let person = |id: i64, name: &str, file: &str| {
        let url = format!("https://static.tvmaze.com/uploads/images/{file}");
        json!({"person": {"id": id, "name": name, "image": {"original": url}},
            "character": {"name": "Part"}})
    };
    let mut nobody = person(9, "Cy Dun", "none.jpg");
    nobody["person"]["image"] = Value::Null;
    let cast = json!([
        person(8, "Ann Lee", "ann.jpg"),
        person(5, "Bo Ray", "bo.jpg"),
        nobody
    ]);
    let body = json!({"id": 7, "name": "A Show", "_embedded": {"cast": cast}});
    answer(&db, "tvmaze", "tv", "7", body).await;
    service.cli(&["reparse", "--provider", "tvmaze"]).await;
    let bo = "Bo Ray tvmaze https://static.tvmaze.com/uploads/images/bo.jpg";
    assert_eq!(
        db.sql(shown).await,
        format!("Ann Lee tmdb /ann.jpg, {bo}, Cy Dun none")
    );

    // Only a portrait that changes is a change of the title.
    let since = "UPDATE heya.items SET changed_at='2020-01-01' WHERE id=1";
    let told = "SELECT changed_at>'2020-01-01' FROM heya.items WHERE id=1";
    db.sql(since).await;
    service.cli(&["reparse", "--provider", "tvmaze"]).await;
    assert_eq!(db.sql(told).await, "f", "read again without news");
    // Another title with Bo and an answer of its own shows the portrait too.
    db.sql(
        "INSERT INTO heya.items(id,kind,title,changed_at) OVERRIDING SYSTEM VALUE
             VALUES(900,'movie','A Film','2020-01-01');
         INSERT INTO heya.credits(item_id,person_id,provider,job_id,character)
         SELECT 900,c.person_id,c.provider,c.job_id,c.character FROM heya.credits c
             JOIN heya.items i ON i.id=c.person_id
             WHERE i.title='Bo Ray' AND c.provider='tmdb' LIMIT 1;
         WITH s AS (INSERT INTO heya.sources(item_id,provider,section,key,state)
             VALUES(900,'tmdb','movie','900','ready') RETURNING id)
         INSERT INTO heya.answers(source_id,checksum,body) SELECT id,sha256('x'),'x' FROM s",
    )
    .await;
    db.sql(
        "UPDATE heya.items SET image_id=NULL WHERE title='Bo Ray';
         DELETE FROM heya.artwork WHERE provider='tvmaze'",
    )
    .await;
    service.cli(&["reparse", "--provider", "tvmaze"]).await;
    assert_eq!(db.sql(told).await, "t", "a new portrait");
    let film = "SELECT changed_at>'2020-01-01' FROM heya.items WHERE id=900";
    assert_eq!(db.sql(film).await, "t", "in every title with the person");

    tmdb(json!("/bo.jpg")).await;
    let both = "Ann Lee tmdb /ann.jpg, Bo Ray tmdb /bo.jpg, Cy Dun none";
    assert_eq!(db.sql(shown).await, both);
    service.cli(&["reparse", "--provider", "tvmaze"]).await;
    assert_eq!(db.sql(shown).await, both, "TVmaze does not take it back");
}
