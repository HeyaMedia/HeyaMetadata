//! The series of albums, without the lists that others made of albums.
use serde_json::{Value, json};

use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_album_names_its_series_and_no_chart() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "series"]).await;
    // Three volumes, one of them a release, a special edition without a number
    // and a chart that holds the first volume and three other albums.
    db.sql(
        "INSERT INTO items(uuid,kind,title,date)
             SELECT ('00000000-0000-4000-8000-00000000000'||n)::uuid,kind::item_kind,title,date
             FROM (VALUES (1,'series','Night Trains',NULL),(2,'series','100 Greatest Albums',NULL),
                 (3,'album','Night Trains, Vol. 1','1997-05-01'),(4,'album','Night Trains Vol. 2','1998-00-00'),
                 (5,'release','Night Trains 3',NULL),(6,'album','Night Trains: The Best','2005-01-01'),
                 (7,'album','Tide',NULL),(8,'album','Ebb',NULL),(9,'album','Flood',NULL)) v(n,kind,title,date)
             ORDER BY n;
         INSERT INTO link_types(id,from_kind,to_kind,musicbrainz_id,name) VALUES
             (1,'album','series',gen_random_uuid(),'part of'),(2,'release','series',gen_random_uuid(),'part of');
         INSERT INTO links(id,from_id,to_id,from_position,to_position,type_id)
             SELECT v.id,a.id,s.id,0,v.place,CASE a.kind WHEN 'album' THEN 1 ELSE 2 END
             FROM (VALUES (1,'Night Trains','Night Trains: The Best',0),(2,'Night Trains','Night Trains, Vol. 1',1),
                 (3,'Night Trains','Night Trains Vol. 2',2),(4,'Night Trains','Night Trains 3',3),
                 (5,'100 Greatest Albums','Night Trains, Vol. 1',1),(6,'100 Greatest Albums','Tide',2),
                 (7,'100 Greatest Albums','Ebb',3),(8,'100 Greatest Albums','Flood',4)) v(id,series,album,place)
             JOIN items s ON s.title=v.series AND s.kind='series' JOIN items a ON a.title=v.album;
         INSERT INTO link_details(link_id,ordering,attribute_values)
             SELECT id,to_position,CASE WHEN to_position>0 THEN ARRAY[to_position::text] END FROM links;",
    )
    .await;
    let running = service.start("serve").await;
    let id = |n: u32| json!(format!("00000000-0000-4000-8000-00000000000{n}"));
    let ask = async |albums: Value| {
        running
            .api()
            .post(
                &token,
                "/v1/catalog/album-series",
                &json!({"albums":albums}),
                200,
            )
            .await
    };
    let found = ask(json!([id(3)])).await;
    assert_eq!(
        found,
        json!([{"id":id(1),"title":"Night Trains","albums":[
            {"id":id(6),"release":false,"title":"Night Trains: The Best","year":2005},
            {"id":id(3),"release":false,"title":"Night Trains, Vol. 1","year":1997,"number":"1"},
            {"id":id(4),"release":false,"title":"Night Trains Vol. 2","year":1998,"number":"2"},
            {"id":id(5),"release":true,"title":"Night Trains 3","number":"3"}]}])
    );
    assert_eq!(ask(json!([id(5)])).await, found);
    assert_eq!(ask(json!([id(7)])).await, json!([]));
    running.stop().await;
}
