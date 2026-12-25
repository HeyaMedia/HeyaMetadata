use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::json;

use super::support::{Database, Postgres, Service};

/// Keep an answer for an entry of the show, in place of its former one.
async fn answer(db: &Database<'_>, provider: &str, key: &str, body: &str) {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(body.as_bytes()).unwrap();
    let body = hex::encode(gzip.finish().unwrap());
    db.sql(&format!(
        "DELETE FROM sources WHERE provider='{provider}' AND key='{key}';
         WITH s AS (INSERT INTO sources(item_id,provider,section,key,state)
            VALUES(1,'{provider}','anime','{key}','ready') RETURNING id)
         INSERT INTO answers(source_id,checksum,body)
         SELECT id,sha256('{body}'),decode('{body}','hex') FROM s"
    ))
    .await;
}

async fn anidb(db: &Database<'_>, entry: u32, related: &[(u32, &str)]) {
    let related: String = related
        .iter()
        .map(|(id, role)| format!("<anime id=\"{id}\" type=\"{role}\">Title {id}</anime>"))
        .collect();
    let body = format!(
        "<anime id=\"{entry}\"><type>TV Series</type><titles>\
         <title xml:lang=\"en\" type=\"main\">Entry {entry}</title></titles>\
         <relatedanime>{related}</relatedanime></anime>"
    );
    answer(db, "anidb", &format!("7/{entry}/{entry}"), &body).await;
}

async fn anilist(db: &Database<'_>, entry: u32, media: u32, liked: &[(u32, u32)]) {
    let nodes: Vec<_> = liked
        .iter()
        .map(|(id, rating)| {
            json!({"rating": rating, "mediaRecommendation":
                {"id": id, "type": "ANIME", "title": {"english": format!("Liked {id}")}}})
        })
        .collect();
    let body = json!({"data": {"Media": {"id": media, "type": "ANIME", "format": "TV",
        "title": {"english": format!("Entry {entry}")}, "recommendations": {"nodes": nodes}}}});
    let key = format!("7/{entry}/{media}");
    answer(db, "anilist", &key, &body.to_string()).await;
}

/// Each season of an anime has an answer of its own. One of them read again
/// leaves what the others say, and takes back only what it said itself.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_keeps_the_relations_of_the_others() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO items(id,kind,title) OVERRIDING SYSTEM VALUE VALUES(1,'show','A Show');
         INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1,'show','tvdb','7')",
    )
    .await;
    let read = async |provider: &str| {
        let one = ["reparse", "--provider", provider, "--item", "1"];
        service.cli(&one).await;
        db.sql(&format!(
            "SELECT string_agg(r.type||' '||i.title||coalesce(' '||r.position||' '||r.score,''),', '
                 ORDER BY r.type,i.title)
             FROM relations r JOIN items i ON i.id=r.other_id
             WHERE r.item_id=1 AND r.provider='{provider}' AND r.type<>'franchise'"
        ))
        .await
    };
    anidb(&db, 10, &[(30, "Sequel"), (31, "Summary")]).await;
    anidb(&db, 20, &[(40, "Sequel"), (31, "Summary")]).await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Sequel Title 40, related:Summary Title 31"
    );
    let entries = "SELECT count(*) FROM relations WHERE item_id=1 AND type='franchise'";
    assert_eq!(db.sql(entries).await, "2");
    // The second entry has another sequel now. That of the first one stays.
    anidb(&db, 20, &[(41, "Sequel"), (31, "Summary")]).await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Sequel Title 41, related:Summary Title 31"
    );

    // An entry that is withdrawn takes only what no other names.
    db.sql("DELETE FROM sources WHERE key='7/20/20'").await;
    assert_eq!(
        read("anidb").await,
        "related:Sequel Title 30, related:Summary Title 31"
    );

    anilist(&db, 10, 100, &[(500, 9), (501, 8)]).await;
    anilist(&db, 20, 200, &[(502, 7), (500, 3)]).await;
    let liked =
        "recommendation Liked 500 1 9, recommendation Liked 501 2 8, recommendation Liked 502 1 7";
    assert_eq!(read("anilist").await, liked);
    // Both seasons' names stay names of the show.
    let names = "SELECT string_agg(DISTINCT title,', ' ORDER BY title) FROM titles
         WHERE item_id=1 AND provider='anilist'";
    assert_eq!(db.sql(names).await, "Entry 10, Entry 20");
    // Without news nothing is written, whichever entry is read last.
    db.sql("UPDATE items SET changed_at='2020-01-01' WHERE id=1")
        .await;
    assert_eq!(read("anilist").await, liked);
    read("anidb").await;
    let told = "SELECT changed_at>'2020-01-01' FROM items WHERE id=1";
    assert_eq!(db.sql(told).await, "f");
}
