//! A store release leaves the MusicBrainz release it was joined with, and can
//! be joined again.

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use serde_json::json;

use super::support::{Postgres, Service};

/// The kept answer of a single of one song of 157 seconds, as a `bytea` literal.
fn single(count: u32) -> String {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(
        json!({"id":901,"title":"Tide (Deluxe)","nb_tracks":count,"release_date":"2024-03-01",
            "record_type":"single","upc":"0000000000901","artist":{"id":900,"name":"Someone"},
            "tracks":{"data":[{"id":902,"title":"Tide","duration":157,
                "artist":{"id":900,"name":"Someone"}}]}})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let hex: String = gzip
        .finish()
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("'\\x{hex}'::bytea")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_joined_store_release_parts_and_comes_back() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let answer = single(1);
    let was = "00000000-0000-7000-8000-000000000001";
    let now = "00000000-0000-4000-8000-000000000002";
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES('{now}','release','Tide');
         INSERT INTO releases(item_id) SELECT id FROM items;
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'release','deezer','901' FROM items;
         INSERT INTO titles(item_id,position,is_primary,provider,type,title)
             SELECT id,1,true,'deezer','main','Tide (Deluxe)' FROM items;
         INSERT INTO sources(item_id,provider,section,key,state)
             SELECT id,'deezer','release','901','ready' FROM items;
         INSERT INTO answers(source_id,checksum,body)
             SELECT id,decode(repeat('00',32),'hex'),{answer} FROM sources;
         INSERT INTO item_merges(old_uuid,new_uuid) VALUES('{was}','{now}');"
    ))
    .await;
    let holds = "SELECT string_agg(right(i.uuid::text,1)||':'||x.value,',' ORDER BY 1)
         FROM items i JOIN external_ids x ON x.item_id=i.id AND x.provider='deezer'
         JOIN sources s ON s.item_id=i.id AND s.section='release'
         WHERE i.kind='release'";
    let folder = std::env::temp_dir().join(format!("heya-part-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&folder).unwrap();
    let (list, before) = (folder.join("list"), folder.join("before"));
    std::fs::write(&list, format!("{was} {now} deezer\n")).unwrap();
    let (list, saved) = (list.to_str().unwrap(), before.to_str().unwrap());
    service.cli(&["part-releases", list]).await;
    assert_eq!(db.sql(holds).await.trim(), "2:901");

    service
        .cli(&["part-releases", list, "--apply", saved])
        .await;
    assert_eq!(db.sql(holds).await.trim(), "1:901");
    assert_eq!(
        db.sql(&format!(
            "SELECT i.title||' '||i.date||' '||(SELECT count(*) FROM tracks t WHERE t.release_id=i.id)
                 ||' '||(SELECT count(*) FROM match_decisions d WHERE d.item_id=i.id)
                 ||' '||(SELECT count(*) FROM item_merges) FROM items i WHERE i.uuid='{was}'"
        ))
        .await
        .trim(),
        "Tide (Deluxe) 2024-03-01 0 1 0"
    );

    service.cli(&["part-releases", "--back", saved]).await;
    assert_eq!(db.sql(holds).await.trim(), "2:901");
    assert_eq!(
        db.sql(&format!(
            "SELECT count(*)||' '||(SELECT count(*) FROM titles)||' '||(SELECT count(*) FROM item_merges)
             FROM items WHERE uuid='{was}'"
        ))
        .await
        .trim(),
        "0 1 1"
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_row_and_the_page_say_one_title() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "rows"]).await;
    let release = "00000000-0000-4000-8000-000000000002";
    let artist = "00000000-0000-4000-8000-000000000003";
    db.sql(&format!(
        "INSERT INTO items(uuid,kind,title) VALUES
             ('{release}','release','Tide'),('{artist}','artist','Someone');
         INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items;
         INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
         INSERT INTO releases(item_id) SELECT id FROM items WHERE kind='release';
         INSERT INTO titles(item_id,position,is_primary,provider,type,title)
             SELECT id,1,false,'deezer','main','Tide (Deluxe)' FROM items WHERE kind='release';
         INSERT INTO relations(item_id,other_id,position,type,provider)
             SELECT a.id,r.id,0,'release','musicbrainz' FROM items a, items r
             WHERE a.kind='artist' AND r.kind='release';"
    ))
    .await;
    let running = service.start("serve").await;
    let page = running
        .api()
        .authenticated(&token, &format!("/v1/catalog/{release}"), 200)
        .await;
    assert_eq!(page["record"]["title"], "Tide (Deluxe)", "{page}");
    let rows = running
        .api()
        .authenticated(
            &token,
            &format!("/v1/catalog/{artist}/links?relation=release"),
            200,
        )
        .await;
    assert_eq!(rows["links"][0]["title"], "Tide (Deluxe)", "{rows}");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_linked_release_of_another_programme_is_not_joined() {
    let pg = Postgres::start("256m").await;
    // The shop's single is 157 seconds; MusicBrainz links it to a release with
    // these songs. A length of 0 is unknown.
    for (name, count, songs, joined) in [
        ("longer", 1, &[214][..], false),
        ("within", 1, &[170], true),
        ("more", 1, &[157, 214], false),
        // The shop has two songs and its list stops after one.
        ("cut", 2, &[157, 214], true),
        ("unknown", 1, &[0], true),
    ] {
        let db = pg.database(name).await;
        let service = Service::metadata(db.url());
        service.cli(&["migrate"]).await;
        let lengths = songs
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        db.sql(&format!(
            "INSERT INTO items(uuid,kind,title) VALUES
                 ('00000000-0000-4000-8000-000000000002','release','Tide'),
                 ('00000000-0000-7000-8000-000000000001','release','Tide');
             INSERT INTO releases(item_id) SELECT id FROM items;
             INSERT INTO musicbrainz_records(item_id,sequence)
                 SELECT id,1 FROM items WHERE right(uuid::text,1)='2';
             INSERT INTO websites(item_id,ended,provider,type,url)
                 SELECT id,false,'musicbrainz','streaming','https://www.deezer.com/album/901'
                 FROM items WHERE right(uuid::text,1)='2';
             INSERT INTO discs(release_id,position,track_count)
                 SELECT id,1,{count} FROM items WHERE right(uuid::text,1)='2';
             WITH made AS (INSERT INTO items(kind,title)
                 SELECT 'song','Tide '||n FROM generate_series(1,{count}) n RETURNING id,title)
             INSERT INTO songs(item_id) SELECT id FROM made;
             INSERT INTO tracks(release_id,disc_id,song_id,position,length_ms)
                 SELECT d.release_id,d.id,s.item_id,w.n,nullif(w.seconds,0)*1000
                 FROM discs d, unnest(ARRAY[{lengths}]) WITH ORDINALITY w(seconds,n)
                 JOIN items i ON i.title='Tide '||w.n JOIN songs s ON s.item_id=i.id;
             INSERT INTO sources(item_id,provider,section,key,state)
                 SELECT id,'deezer','release','901','ready' FROM items
                 WHERE right(uuid::text,1)='1' AND kind='release';
             INSERT INTO answers(source_id,checksum,body)
                 SELECT id,decode(repeat('00',32),'hex'),{answer} FROM sources;",
            count = songs.len(),
            answer = single(count),
        ))
        .await;
        service.cli(&["reparse", "--provider", "deezer"]).await;
        let releases = db
            .sql("SELECT count(*) FROM items WHERE kind='release'")
            .await;
        assert_eq!(releases.trim(), if joined { "1" } else { "2" }, "{name}");
    }
}
