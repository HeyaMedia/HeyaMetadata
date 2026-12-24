use super::support::{Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn people_of_one_name_in_one_cast_are_joined() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    // A title with one person of the name in each cast, and a title whose cast
    // has two TVmaze people of a name.
    db.sql(
        "INSERT INTO heya.terms(family,code,name) VALUES('job','actor','Actor')
         ON CONFLICT DO NOTHING",
    )
    .await;
    for (id, kind, title) in [
        (1, "show", "First"),
        (2, "show", "Second"),
        (3, "show", "Third"),
        (11, "person", "Ann Lee"),
        (12, "person", "Ann Lee"),
        (21, "person", "Bo Ray"),
        (22, "person", "Bo Ray"),
        (23, "person", "Bo Ray"),
        (31, "person", "Cy Dun"),
        (32, "person", "Cy Dun"),
    ] {
        db.sql(&format!(
            "INSERT INTO heya.items(id,kind,title) OVERRIDING SYSTEM VALUE
             VALUES({id},'{kind}','{title}')"
        ))
        .await;
    }
    db.sql("INSERT INTO heya.people(item_id) SELECT id FROM heya.items WHERE kind='person'")
        .await;
    for (person, provider) in [
        (11, "tvmaze"),
        (12, "tmdb"),
        (21, "tvmaze"),
        (22, "tvmaze"),
        (23, "tmdb"),
        (31, "tvmaze"),
        (32, "tmdb"),
    ] {
        db.sql(&format!(
            "INSERT INTO heya.external_ids(item_id,kind,provider,value)
             VALUES({person},'person','{provider}','{person}')"
        ))
        .await;
    }
    let cast = async |title: i32, person: i32, provider: &str| {
        db.sql(&format!(
            "INSERT INTO heya.credits(item_id,person_id,provider,job_id,character)
             SELECT {title},{person},'{provider}',id,'part {person}' FROM heya.terms
             WHERE family='job' AND code='actor'"
        ))
        .await;
    };
    cast(1, 11, "tvmaze").await;
    cast(1, 12, "tmdb").await;
    cast(2, 21, "tvmaze").await;
    cast(2, 22, "tvmaze").await;
    cast(2, 23, "tmdb").await;

    let worker = service.start("worker").await;
    let run = async || {
        let before = db.sql("SELECT count(*) FROM heya.task_runs").await;
        service.cli(&["cron", "run", "cleanup"]).await;
        eventually("the hourly run", async || {
            (db.sql("SELECT count(*) FROM heya.task_runs WHERE outcome='completed'")
                .await
                != before)
                .then_some(())
        })
        .await;
    };
    // The first run reads all people.
    run().await;
    let people = "SELECT string_agg(id::text,',' ORDER BY id) FROM heya.items WHERE kind='person'";
    assert_eq!(db.sql(people).await, "12,21,22,23,31,32");

    // A cast saved later is read only when its title is noted.
    cast(3, 31, "tvmaze").await;
    cast(3, 32, "tmdb").await;
    run().await;
    assert_eq!(db.sql(people).await, "12,21,22,23,31,32");
    db.sql("INSERT INTO heya.people_join_due(title_id) VALUES(3)")
        .await;
    run().await;
    assert_eq!(db.sql(people).await, "12,21,22,23,32");
    assert_eq!(
        db.sql("SELECT count(*) FROM heya.people_join_due").await,
        "0"
    );
    assert_eq!(db.sql("SELECT count(*) FROM heya.item_merges").await, "2");
    worker.stop().await;
}
