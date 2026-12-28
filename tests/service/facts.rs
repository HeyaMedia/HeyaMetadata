//! What links an item to others: a soundtrack to its film, and back.
use axum::response::{IntoResponse, Json};
use serde_json::{Value, json};
use std::io::Write;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_film_and_its_soundtrack_lead_to_each_other() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let uuid = |n: u32| format!("11111111-2222-4333-8444-{n:012}");
    db.sql(&format!(
        "WITH i AS (INSERT INTO heya.items(uuid,kind,title,date) VALUES
             ('{}','movie','The Paper Harbour','2020-01-02'),
             ('{}','album','The Paper Harbour: The Score','2020-02-01'),
             ('{}','album','Harbour Single','2020-01-01'),
             ('{}','artist','Low Tide',NULL),
             ('{}','movie','Another Film','2021-01-01') RETURNING id,uuid,kind),
           t AS (INSERT INTO heya.terms(family,code,name)
             VALUES('other album type','22a628ad-c082-3c4f-b1b6-d41665107b88','Soundtrack') RETURNING id),
           e AS (INSERT INTO heya.external_ids(item_id,kind,provider,value)
             SELECT id,'movie','imdb',CASE uuid WHEN '{}' THEN 'tt0000001' ELSE 'tt0000002' END
             FROM i WHERE kind='movie'),
           a AS (INSERT INTO heya.artists(item_id) SELECT id FROM i WHERE kind='artist' RETURNING item_id),
           c AS (INSERT INTO heya.artist_credits SELECT FROM a RETURNING id),
           n AS (INSERT INTO heya.artist_credit_names(artist_credit_id,artist_id,position,name)
             SELECT c.id,a.item_id,0,'Low Tide' FROM c,a),
           l AS (INSERT INTO heya.albums(item_id,artist_credit_id,other_type_ids)
             SELECT i.id,c.id,CASE uuid WHEN '{}' THEN ARRAY[t.id] END FROM i,c,t WHERE i.kind='album')
         INSERT INTO heya.websites(item_id,type,url,provider)
           SELECT id,'IMDb','https://www.imdb.com/title/tt0000001/','musicbrainz' FROM i WHERE kind='album'",
        uuid(1), uuid(2), uuid(3), uuid(4), uuid(5), uuid(1), uuid(2)
    ))
    .await;
    let server = service.start("serve").await;
    let api = server.api();
    let token = format!("open_{}", "ab".repeat(32));
    let path = |n| format!("/v1/items/{}/facts", uuid(n));
    let film = api.authenticated(&token, &path(1), 200).await;
    let albums = film["soundtracks"].as_array().unwrap();
    assert_eq!(albums.len(), 1, "a single is no soundtrack: {film}");
    assert_eq!(albums[0]["id"], uuid(2));
    assert_eq!(albums[0]["people"][0]["id"], uuid(4));
    assert_eq!(film["sources"][0]["name"], "MusicBrainz");
    let album = api.authenticated(&token, &path(2), 200).await;
    assert_eq!(album["soundtrack_of"][0]["id"], uuid(1));
    assert_eq!(album["soundtrack_of"].as_array().unwrap().len(), 1);
    for none in [3, 5] {
        let none = api.authenticated(&token, &path(none), 200).await;
        assert!(none.get("sources").is_none(), "{none}");
    }
    api.authenticated(&token, &path(9), 404).await;
    server.stop().await;
}

/// The prizes come out of the answer that is kept already, and the names of
/// what it mentions from a few questions. A winner is found by the TMDB number.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn wikidata_gives_a_film_its_prizes_and_the_book_behind_it() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    fn thing(id: u32) -> Value {
        json!({"datavalue": {"value": {"id": format!("Q{id}")}}})
    }
    fixture.request_route("/w/api.php", |request, _| {
        let query = request.uri.query().unwrap_or_default().replace("%7C", "|");
        let ids = query.split('&').find_map(|pair| pair.strip_prefix("ids=")).unwrap();
        let entities: serde_json::Map<String, Value> = ids
            .split('|')
            .map(|id| {
                let (name, claims) = match id {
                    "Q10" => ("Academy Award for Best Sound", json!({"P31": [{"mainsnak": thing(19020)}]})),
                    "Q11" => ("The Harbour Book", json!({"P31": [{"mainsnak": thing(571)}],
                        "P648": [{"mainsnak":{"datavalue":{"value":"OL123W"}}}], "P50": [{"mainsnak": thing(13), "rank": "normal"}]})),
                    "Q12" => ("Somebody Else", json!({"P4985": [{"mainsnak": {"datavalue": {"value": "77"}}, "rank": "normal"}],
                        "P166": [{"mainsnak": thing(10), "rank": "normal", "qualifiers": {"P1686": [thing(1)]}}]})),
                    "Q13" => ("Nobody Special", json!({})),
                    "Q1" => ("The Paper Harbour", json!({})),
                    "Q15" => ("Tide Cycle", json!({})),
                    _ => ("Port Island", json!({})),
                };
                (id.to_owned(), json!({"id": id, "labels": {"en": {"value": name}}, "claims": claims}))
            })
            .collect();
        Json(json!({"entities": entities})).into_response()
    });
    let mut service = Service::metadata(db.url());
    for (key, value) in [
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_ONLY", "wikidata_facts".into()),
    ] {
        service.settings.insert(key, value);
    }
    service.cli(&["migrate"]).await;
    let kept = json!({"entities": {"Q1": {"id": "Q1", "labels": {"en": {"value": "The Paper Harbour"}}, "claims": {
        "P166": [{"mainsnak": thing(10), "rank": "normal", "qualifiers": {
            "P585": [{"datavalue": {"value": {"time": "+2021-04-01T00:00:00Z"}}}], "P1346": [thing(12)]}}],
        "P1411": [{"mainsnak": thing(10), "rank": "normal", "qualifiers": {"P2453": [thing(12)]}}],
        "P144": [{"mainsnak": thing(11), "rank": "normal"}],
        "P179": [{"mainsnak": thing(15), "qualifiers":{"P1545":[{"datavalue":{"value":"2"}}]}}],
        "P840": [{"mainsnak": thing(14)}],
        "P2408": [{"mainsnak": thing(16)}],
        "P915": [{"mainsnak": thing(14), "rank": "normal"}]}}}});
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    packed.write_all(kept.to_string().as_bytes()).unwrap();
    let body: String = packed
        .finish()
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let uuid = |n: u32| format!("11111111-2222-4333-8444-{n:012}");
    db.sql(&format!(
        "WITH i AS (INSERT INTO heya.items(uuid,kind,title,date) VALUES
             ('{}','movie','The Paper Harbour','2020-01-02'),('{}','person','Some Body',NULL) RETURNING id,kind),
           e AS (INSERT INTO heya.external_ids(item_id,kind,provider,value)
             SELECT id,kind,CASE kind WHEN 'movie' THEN 'wikidata' ELSE 'tmdb' END,
               CASE kind WHEN 'movie' THEN 'Q1' ELSE '77' END FROM i),
           p AS (INSERT INTO heya.providers(provider,interval_ms,slots) VALUES('wikidata',1000,1) ON CONFLICT DO NOTHING),
           s AS (INSERT INTO heya.sources(provider,section,key,state,item_id,checked_at)
             SELECT 'wikidata','movie','Q1','ready',id,now() FROM i WHERE kind='movie' RETURNING id)
         INSERT INTO heya.answers(source_id,received_at,checksum,body)
           SELECT id,now(),sha256(decode('{body}','hex')),decode('{body}','hex') FROM s",
        uuid(1), uuid(2)
    ))
    .await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    let api = server.api();
    eventually("all names", async || {
        let left =
            "SELECT count(*) FILTER(WHERE asked_at IS NULL)||'/'||count(*) FROM heya.wiki_entities";
        (db.sql(left).await == "0/8").then_some(())
    })
    .await;
    let token = format!("open_{}", "ab".repeat(32));
    let path = |n| format!("/v1/items/{}/facts", uuid(n));
    let hidden = api.authenticated(&token, &path(1), 200).await;
    assert!(
        hidden.get("awards").is_none(),
        "nobody has said that it may show"
    );
    db.sql("UPDATE heya.source_rules SET public=true WHERE provider='wikidata_facts'")
        .await;
    db.sql("INSERT INTO heya.wiki_entities(id,name,asked_at) VALUES (17,'First Tide',now()),(18,'Last Tide',now());
            INSERT INTO heya.wiki_facts(subject,object,type,position,number) VALUES (17,15,'part_of',0,'1'),(18,15,'part_of',0,'3')").await;
    let film = api.authenticated(&token, &path(1), 200).await;
    let awards = &film["awards"];
    assert_eq!(
        (&awards["won"], &awards["nominated"]),
        (&json!(1), &json!(1)),
        "{film}"
    );
    assert_eq!(awards["list"][0]["family"], "oscar");
    assert_eq!(awards["list"][0]["year"], 2021);
    assert_eq!(awards["list"][0]["people"][0]["id"], uuid(2));
    assert_eq!(film["based_on"][0]["kind"], "book");
    assert_eq!(film["based_on"][0]["people"][0]["title"], "Nobody Special");
    assert_eq!(film["filmed_in"][0]["title"], "Port Island");
    assert_eq!(film["based_on"][0]["openlibrary_work"], "OL123W");
    assert_eq!(film["set_in"][0]["kind"], "place");
    assert_eq!(film["set_in"][1]["kind"], "time");
    assert_eq!(film["orders"][0]["franchise"]["title"], "Tide Cycle");
    assert_eq!(film["orders"][0]["position"], 2);
    assert_eq!(film["orders"][0]["previous"]["title"], "First Tide");
    assert_eq!(film["orders"][0]["next"]["title"], "Last Tide");
    let person = api.authenticated(&token, &path(2), 200).await;
    assert_eq!(person["awards"]["won"], 1);
    assert_eq!(person["awards"]["nominated"], 1);
    assert_eq!(person["awards"]["list"][0]["year"], 2021);
    assert_eq!(
        person["awards"]["list"][0]["work"]["id"],
        uuid(1),
        "{person}"
    );
    db.sql("INSERT INTO heya.wiki_facts(subject,object,type,position,number) VALUES (19,15,'part_of',0,'3')").await;
    let ambiguous = api.authenticated(&token, &path(1), 200).await;
    assert!(ambiguous["orders"][0].get("next").is_none());
    db.sql(&format!(
        "WITH c AS (INSERT INTO heya.items(uuid,kind,title) VALUES ('{}','collection','Tide Box') RETURNING id)
         INSERT INTO heya.relations(item_id,other_id,provider,type)
           SELECT c.id,i.id,'tmdb','member' FROM c,heya.items i WHERE i.uuid='{}'",uuid(3),uuid(1)
    )).await;
    let collection = api.authenticated(&token, &path(1), 200).await;
    assert!(collection.get("orders").is_none());
    worker.stop().await;
    server.stop().await;
}
