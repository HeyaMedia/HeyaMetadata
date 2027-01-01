use reqwest::{Method, header};
use serde_json::json;

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn refresh_takes_a_share_of_each_provider_that_is_on() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb,tvdb,tvmaze".into()),
    ]);
    service.cli(&["migrate"]).await;
    for task in [
        "cleanup",
        "anime_collections",
        "thexem_maps",
        "viewing_orders",
    ] {
        service.cli(&["cron", "pause", task]).await;
    }
    // A worker that starts says which providers have credentials. Wait for that,
    // so that it does not undo what follows.
    db.sql("UPDATE providers SET blocked_until='infinity' WHERE provider='tmdb'")
        .await;
    let worker = service.start("worker").await;
    eventually("the worker has read its credentials", async || {
        (db.sql("SELECT blocked_until IS NULL FROM providers WHERE provider='tmdb'")
            .await
            == "t")
            .then_some(())
    })
    .await;
    // All three are pacing. tmdb starts once in 45 s, so its share of a run is
    // two. tvdb is paused and tvmaze has no credentials: both are off.
    db.sql(
        "UPDATE providers SET next_start_at=now()+interval '1 hour',
            interval_ms=CASE provider WHEN 'tmdb' THEN 45000 ELSE interval_ms END,
            paused=(provider='tvdb'),
            blocked_until=CASE provider WHEN 'tvmaze' THEN 'infinity'::timestamptz END
         WHERE provider IN ('tmdb','tvdb','tvmaze')",
    )
    .await;
    db.sql(
        "WITH film AS (
             INSERT INTO items(uuid,kind,title)
             SELECT gen_random_uuid(),'movie','Film '||n FROM generate_series(1,3) n
             RETURNING id
         ), wanted AS (
             SELECT p AS provider,id,id::text AS key FROM film,
                 unnest(ARRAY['tmdb','tvdb','tvmaze']) p
         ), named AS (
             INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'movie',provider,key FROM wanted
         )
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
         SELECT id,provider,'movie',key,'ready',now()-interval '46 days' FROM wanted",
    )
    .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("refresh", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='refresh'")
            .await
            == "completed")
            .then_some(())
    })
    .await;
    assert_eq!(
        db.sql(
            "SELECT string_agg(provider||' '||state||' '||n, ', ' ORDER BY provider,state)
             FROM (SELECT provider,state,count(*) n FROM sources GROUP BY 1,2) s",
        )
        .await,
        "tmdb ready 1, tmdb waiting 2, tvdb ready 3, tvmaze ready 3"
    );
    // In the ordinary line: a request goes before it.
    assert_eq!(
        db.sql("SELECT count(*) FROM sources WHERE state='waiting' AND retry_at>'-infinity'")
            .await,
        "2"
    );
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn scheduler_roles_and_refresh() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb".into()),
    ]);
    service.cli(&["migrate"]).await;
    let list = service.json(&["cron", "list"]).await;
    let scheduled = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !row["next_run"].is_null())
        .map(|row| row["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        scheduled,
        [
            "anime_collections",
            "artist_join",
            "cleanup",
            "thexem_maps",
            "viewing_orders"
        ]
    );
    // What follows is about one schedule. The others are checked above.
    for task in [
        "anime_collections",
        "artist_join",
        "thexem_maps",
        "viewing_orders",
    ] {
        service.cli(&["cron", "pause", task]).await;
    }
    service
        .cli_result(&["cron", "set", "refresh", "not a schedule"], false)
        .await;
    service.cli(&["cron", "set", "refresh", "1 4 * * *"]).await;
    service.cli(&["cron", "pause", "refresh"]).await;
    assert_eq!(
        db.sql("SELECT count(*) FROM tasks WHERE isfinite(next_run_at)")
            .await,
        "1"
    );
    let once = || service.cli(&["cron", "once"]);
    tokio::join!(once(), once(), once(), once());
    assert_eq!(db.sql("SELECT count(*) FROM task_runs").await, "1");
    service.cli_result(&["cron", "run", "cleanup"], false).await;
    db.sql("UPDATE tasks SET next_run_at=now()-interval '10 days' WHERE name='cleanup'")
        .await;
    let cron = service.start("cron").await;
    eventually("cron advances cleanup", async || {
        (db.sql("SELECT count(*) FROM tasks WHERE isfinite(next_run_at) AND next_run_at>now()")
            .await
            == "1")
            .then_some(())
    })
    .await;
    cron.stop().await;
    assert_eq!(db.sql("SELECT count(*) FROM task_runs").await, "1");
    assert_eq!(
        db.sql("SELECT state FROM river_job WHERE kind='maintenance'")
            .await,
        "available"
    );
    let worker = service.start("worker").await;
    eventually("cleanup completion", async || {
        (db.sql("SELECT outcome FROM task_runs").await == "completed").then_some(())
    })
    .await;
    service.cli(&["cron", "run", "musicbrainz_snapshot"]).await;
    eventually("snapshot failure", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='musicbrainz_snapshot'")
            .await
            == "failed")
            .then_some(())
    })
    .await;
    worker.stop().await;
    assert_eq!(
        service
            .json(&["cron", "history"])
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );

    service.settings.extend([
        ("HEYA_METADATA_CRON", "true".into()),
        ("HEYA_METADATA_WORKER", "true".into()),
    ]);
    service.cli(&["cron", "resume", "refresh"]).await;
    db.sql("UPDATE tasks SET next_run_at=now()-interval '1 day' WHERE name='cleanup'")
        .await;
    let server = service.start("serve").await;
    let api = server.api();
    assert!(
        api.get("/status", 200)
            .await
            .text()
            .contains("Scheduled work")
    );
    eventually("combined HTTP and cron cleanup", async || {
        (db.sql("SELECT count(*) FROM task_runs WHERE outcome='completed'")
            .await
            == "2")
            .then_some(())
    })
    .await;
    fixture.reply(77, 200, json!({"title": "Original"}));
    let discovery = api
        .send(
            api.request(Method::POST, "/v1/discoveries", None)
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"kind": "movie", "ids": {"tmdb": "77"}}).to_string()),
            202,
        )
        .await
        .json();
    assert_eq!(discovery["state"], "pending");
    let path = format!("/v1/requests/{}", discovery["request_id"].as_str().unwrap());
    eventually("fixture discovery", async || {
        let progress = api
            .send(api.request(Method::GET, &path, None), 200)
            .await
            .json();
        match progress["state"].as_str().unwrap() {
            "running" | "queued" => None,
            "ready" => Some(()),
            _ => panic!("Unexpected discovery result: {progress}"),
        }
    })
    .await;
    assert_eq!(db.sql("SELECT count(*) FROM answers").await, "1");
    eventually("every section of the film is answered", async || {
        (db.sql("SELECT count(*) FROM sources WHERE state IN ('ready','missing')")
            .await
            == "3")
            .then_some(())
    })
    .await;
    fixture.reply(77, 200, json!({"title": "New"}));
    db.sql("UPDATE sources SET checked_at=now()-interval '46 days'")
        .await;
    // A provider that is pacing requests does not keep a refresh out of the queue.
    db.sql("UPDATE providers SET next_start_at=now()+interval '3 seconds' WHERE provider='tmdb'")
        .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("scheduled refresh", async || {
        (db.sql("SELECT title FROM items WHERE kind='movie'").await == "New").then_some(())
    })
    .await;
    assert_eq!(
        db.sql("SELECT affected FROM task_runs WHERE name='refresh'")
            .await,
        "1"
    );
    assert_eq!(fixture.calls(77, "en-US"), 2);
    assert_eq!(
        api.get("/stats", 200).await.json()["schedules"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    server.stop().await;
}

/// The season of a show in production is asked for again, the one of an ended
/// show is not. Its new episodes and moved dates arrive, and the change feed
/// names the show.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_running_season_is_read_again() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "tmdb".into()),
    ]);
    service.cli(&["migrate"]).await;
    for task in [
        "cleanup",
        "anime_collections",
        "artist_join",
        "viewing_orders",
    ] {
        service.cli(&["cron", "pause", task]).await;
    }
    let server = service.start("serve").await;
    let worker = service.start("worker").await;
    let show = |id: u32, running: bool| {
        json!({"id": id, "name": format!("Show {id}"), "first_air_date": "2020-01-01",
            "in_production": running,
            "status": if running { "Returning Series" } else { "Ended" },
            "seasons": [{"season_number": 1, "name": "Season 1", "air_date": "2020-01-01"}]})
    };
    let season = |id: u32, episodes: &[(u32, &str)]| {
        let episodes: Vec<_> = episodes
            .iter()
            .map(|(number, date)| {
                json!({"season_number": 1, "episode_number": number, "air_date": date,
                    "name": format!("Part {number}")})
            })
            .collect();
        json!({"id": id * 10 + 1, "season_number": 1, "name": "Season 1", "air_date": "2020-01-01",
            "episodes": episodes})
    };
    for (id, running) in [(5, true), (6, false)] {
        fixture.document(&format!("/3/tv/{id}"), show(id, running));
        fixture.document(
            &format!("/3/tv/{id}/season/1"),
            season(id, &[(1, "2031-01-01")]),
        );
        server.api().discover("tv", &id.to_string()).await;
    }
    // The record of a show asks for its seasons.
    let ready = "SELECT count(*) FROM sources WHERE section='season' AND state='ready'";
    eventually("both seasons", async || {
        (db.sql(ready).await == "2").then_some(())
    })
    .await;
    let position = db.sql("SELECT last_change FROM service").await;
    let episodes = "SELECT coalesce(string_agg(e.number||' '||i.date, ', ' ORDER BY e.number),'')
         FROM episodes e JOIN items i ON i.id=e.item_id
         JOIN seasons n ON n.item_id=e.season_id
         JOIN items w ON w.id=n.show_id WHERE w.title='Show 5'";
    assert_eq!(db.sql(episodes).await, "1 2031-01-01");
    let today = db.sql("SELECT current_date::text").await;
    fixture.document(
        "/3/tv/5/season/1",
        season(5, &[(1, "2031-02-01"), (2, today.as_str())]),
    );
    // A second season is announced.
    let mut announced = show(5, true);
    announced["seasons"]
        .as_array_mut()
        .unwrap()
        .push(json!({"season_number": 2, "name": "Season 2", "air_date": "2031-06-01"}));
    fixture.document("/3/tv/5", announced);
    db.sql("UPDATE sources SET checked_at=now()-interval '8 days'")
        .await;
    service.cli(&["cron", "run", "refresh"]).await;
    let arrived = format!("1 2031-02-01, 2 {today}");
    eventually("the new episode and the moved date", async || {
        (db.sql(episodes).await == arrived).then_some(())
    })
    .await;
    assert_eq!(
        db.sql(&format!(
            "SELECT count(*) FROM changes c JOIN items i ON i.uuid=c.item_uuid
             WHERE i.title='Show 5' AND c.id>{position}"
        ))
        .await,
        "1"
    );
    eventually("the announced season", async || {
        (db.sql(
            "SELECT count(*) FROM seasons n JOIN items w ON w.id=n.show_id
             WHERE w.title='Show 5'",
        )
        .await
            == "2")
            .then_some(())
    })
    .await;
    assert_eq!(fixture.count("/3/tv/6"), 1);
    assert_eq!(fixture.count("/3/tv/5/season/1"), 2);
    assert_eq!(fixture.count("/3/tv/6/season/1"), 1);
    // An episode airs today, and still it is not read again within the week.
    eventually("both seasons at rest", async || {
        (db.sql(ready).await == "2").then_some(())
    })
    .await;
    db.sql("UPDATE sources SET checked_at=now()-interval '6 days'")
        .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("the second run", async || {
        (db.sql("SELECT count(*) FROM task_runs WHERE name='refresh' AND outcome='completed'")
            .await
            == "2")
            .then_some(())
    })
    .await;
    assert_eq!(fixture.count("/3/tv/5/season/1"), 2);
    assert_eq!(fixture.count("/3/tv/6/season/1"), 1);
    worker.stop().await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_chart_of_an_artist_is_read_again_after_a_month() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        ("HEYA_METADATA_REFRESH_PROVIDERS", "deezer".into()),
    ]);
    service.cli(&["migrate"]).await;
    for task in [
        "cleanup",
        "anime_collections",
        "thexem_maps",
        "viewing_orders",
    ] {
        service.cli(&["cron", "pause", task]).await;
    }
    // The provider's next start is an hour away, so nothing queued is fetched.
    let _worker = service.start("worker").await;
    db.sql(
        "UPDATE providers SET next_start_at=now()+interval '1 hour' WHERE provider='deezer';
         INSERT INTO items(uuid,kind,title)
             SELECT gen_random_uuid(),'artist',n FROM unnest(ARRAY['old','new','unasked']) n;
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'artist','deezer',id::text FROM items;
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             SELECT id,'deezer','artist',id::text||'/top','ready',
                 now()-CASE title WHEN 'old' THEN interval '46 days' ELSE interval '5 days' END
             FROM items WHERE title<>'unasked';
         -- MusicBrainz lists the albums of an artist it knows.
         INSERT INTO musicbrainz_records(item_id,sequence)
             SELECT id,1 FROM items WHERE title='old';
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             SELECT id,'deezer','artist',id::text||'/albums','ready',now()-interval '46 days'
             FROM items WHERE title='old';",
    )
    .await;
    service.cli(&["cron", "run", "refresh"]).await;
    eventually("refresh", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='refresh'")
            .await
            == "completed")
            .then_some(())
    })
    .await;
    assert_eq!(
        db.sql(
            "SELECT string_agg(i.title||' '||split_part(s.key,'/',2)||' '||s.state, ', '
                 ORDER BY i.title,s.key)
             FROM sources s JOIN items i ON i.id=s.item_id",
        )
        .await,
        "new top ready, old albums ready, old top waiting"
    );
}

/// Each row says how old an answer is and whether it is due.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn old_answers_are_read_again_by_their_age() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        (
            "HEYA_METADATA_REFRESH_PROVIDERS",
            "anidb,audiodb,omdb,tmdb,wikipedia".into(),
        ),
    ]);
    service.cli(&["migrate"]).await;
    // A worker that starts says which providers have credentials. Wait for that,
    // then keep each of them an hour away, so nothing queued is fetched.
    db.sql("UPDATE providers SET blocked_until='infinity' WHERE provider='tmdb'")
        .await;
    let worker = service.start("worker").await;
    eventually("the worker has read its credentials", async || {
        (db.sql("SELECT blocked_until IS NULL FROM providers WHERE provider='tmdb'")
            .await
            == "t")
            .then_some(())
    })
    .await;
    db.sql(
        "INSERT INTO providers(provider,interval_ms,slots,next_start_at)
             SELECT unnest(ARRAY['anidb','audiodb','omdb','tmdb','wikipedia']),1000,1,now()+interval '1 hour'
             ON CONFLICT(provider) DO UPDATE SET interval_ms=1000,paused=false,blocked_until=NULL,
                 next_start_at=excluded.next_start_at;
         INSERT INTO source_rules(provider,public) VALUES('audiodb',false),('wikipedia',true)
             ON CONFLICT(provider) DO UPDATE SET public=excluded.public;
         INSERT INTO items(uuid,kind,title,date)
             SELECT gen_random_uuid(),k::item_kind,t,d FROM (VALUES
                 ('show','ended','2001-01-01'),('show','running','2001-01-01'),
                 ('movie','old','2001-01-01'),
                 ('movie','new',to_char(current_date-100,'YYYY-MM-DD'))) v(k,t,d);
         INSERT INTO shows(item_id,anime,in_production)
             SELECT id,true,title='running' FROM items WHERE kind='show';
         INSERT INTO external_ids(item_id,kind,provider,value)
             SELECT id,'movie','tmdb',id::text FROM items WHERE title='old';
         INSERT INTO sources(item_id,provider,section,key,state,checked_at)
             SELECT i.id,p,s,replace(k,'ID',i.id::text),'ready',now()-make_interval(days=>d)
             FROM (VALUES
                 ('ended','anidb','anime','1/2/week',8),('ended','anidb','anime','1/2/old',46),
                 ('running','anidb','anime','1/3/day',6),('running','anidb','anime','1/3/week',8),
                 ('old','omdb','movie','tt1-week',8),('old','omdb','movie','tt1-old',46),
                 ('new','omdb','movie','tt2-day',6),('new','omdb','movie','tt2-week',8),
                 ('old','tmdb','movie','ID/watch/providers',8),
                 ('old','tmdb','movie','another-id',46)) v(t,p,s,k,d)
             JOIN items i ON i.title=t;
         INSERT INTO sources(provider,section,key,state,checked_at)
             SELECT p,'artist',p,'ready',now()-interval '46 days'
             FROM unnest(ARRAY['audiodb','wikipedia']) p;",
    )
    .await;
    service.cli(&["cron", "run", "refresh"]).await;
    let waiting = "SELECT string_agg(provider||' '||regexp_replace(key,'^[0-9]+/w','w'), ', '
         ORDER BY provider,key) FROM sources WHERE state='waiting'";
    eventually("refresh", async || {
        (db.sql("SELECT outcome FROM task_runs WHERE name='refresh'")
            .await
            == "completed")
            .then_some(())
    })
    .await;
    assert_eq!(
        db.sql(waiting).await,
        "anidb 1/2/old, anidb 1/3/week, omdb tt1-old, omdb tt2-week, \
         tmdb watch/providers, wikipedia wikipedia"
    );
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_full_import_has_a_queue_of_its_own() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    service.cli(&["cron", "run", "musicbrainz_snapshot"]).await;
    service.cli(&["cron", "run", "cleanup"]).await;
    assert_eq!(
        db.sql(
            "SELECT string_agg(args->>'name'||' '||queue,', ' ORDER BY id) FROM river_job
             WHERE kind='maintenance'"
        )
        .await,
        "musicbrainz_snapshot imports, cleanup maintenance"
    );
    // The worker serves both queues.
    let worker = service.start("worker").await;
    eventually("both tasks", async || {
        (db.sql("SELECT count(*) FROM task_runs WHERE finished_at IS NOT NULL")
            .await
            == "2")
            .then_some(())
    })
    .await;
    worker.stop().await;
}
