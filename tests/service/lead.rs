use std::time::Duration;

use tokio::time::sleep;

use super::support::{Postgres, Service, eventually};

/// The process ID in the name of the connection that holds the worker lock, and
/// the number of that connection's backend.
const HOLDER: &str = "SELECT coalesce((SELECT split_part(a.application_name,' ',3)||' '||a.pid
    FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid
    WHERE l.locktype='advisory' AND l.granted AND l.objsubid=1 AND a.datname=current_database()
        AND (l.classid::bigint<<32 | l.objid::bigint)=x'484559414d440001'::bigint),'')";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn one_worker_at_a_time() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let holder = async || {
        db.sql(HOLDER)
            .await
            .split_once(' ')
            .map(|(process, backend)| (process.to_owned(), backend.to_owned()))
    };
    let done = async |count: &str| {
        eventually("the queued jobs", async || {
            (db.sql("SELECT count(*) FROM river_job WHERE kind='probe' AND state='completed'")
                .await
                == count)
                .then_some(())
        })
        .await;
    };

    let first = service.start("worker").await;
    let (process, _) = holder().await.expect("a holder");
    assert_eq!(process, first.pid().to_string());
    // The second says who holds the lock and runs nothing.
    let second = service
        .start_until("worker", Some("another process holds the work lock"))
        .await;
    assert!(!second.log().contains("worker started"));
    service.cli(&["queue-ping"]).await;
    done("1").await;
    assert!(!second.log().contains("worker started"));

    // The first is killed hard: the second takes over.
    first.kill().await;
    let wanted = second.pid().to_string();
    let (_, backend) = eventually("the second takes over", async || {
        holder().await.filter(|(process, _)| *process == wanted)
    })
    .await;
    service.cli(&["queue-ping"]).await;
    done("2").await;

    // Its connection is cut: it stops, takes the lock again and goes on.
    db.sql(&format!("SELECT pg_terminate_backend({backend})"))
        .await;
    eventually("the lock is taken again", async || {
        holder()
            .await
            .filter(|(process, next)| *process == wanted && *next != backend)
    })
    .await;
    assert!(second.log().contains("lost the work lock"));
    service.cli(&["queue-ping"]).await;
    done("3").await;
    second.stop().await;
}

/// A source on trial is asked from one machine while the released worker goes
/// on. Neither takes the other's requests, nor opens or closes its providers.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_worker_of_some_providers_works_beside_the_other() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql(
        "INSERT INTO providers(provider,interval_ms,slots) VALUES('audiodb',1,1),('later',1,1)
         ON CONFLICT DO NOTHING;
         INSERT INTO sources(provider,section,key,state,retry_at) VALUES
           ('audiodb','artist','1','waiting',now()),('later','artist','1','waiting',now())",
    )
    .await;
    let gates = async || {
        db.sql(
            "SELECT string_agg(provider||' '||coalesce(blocked_until::text,'open'),',' ORDER BY provider)
             FROM providers",
        )
        .await
    };
    let state = async |provider: &str| {
        db.sql(&format!(
            "SELECT state FROM sources WHERE provider='{provider}'"
        ))
        .await
    };

    // The free key of TheAudioDB does not turn it on.
    let mut service = service;
    service
        .settings
        .insert("HEYA_METADATA_AUDIODB_KEY", "123".into());
    let released = service.start("worker").await;
    service.cli(&["queue-ping"]).await;
    eventually("the queue", async || {
        (db.sql("SELECT count(*) FROM river_job WHERE kind='probe' AND state='completed'")
            .await
            == "1")
            .then_some(())
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    let before = gates().await;
    assert!(before.contains("audiodb open") && before.contains("later open"));
    assert_eq!(
        (state("audiodb").await, state("later").await),
        ("waiting".into(), "waiting".into())
    );

    let mut some = Service::metadata(db.url());
    some.settings.insert("HEYA_METADATA_ONLY", "audiodb".into());
    let trial = some.start("worker").await;
    eventually("the trial takes its source", async || {
        (state("audiodb").await != "waiting").then_some(())
    })
    .await;
    assert_eq!(state("later").await, "waiting");
    assert_eq!(gates().await, before);
    assert!(!trial.log().contains("another process holds"));
    trial.stop().await;
    released.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_worker_that_is_still_ending_keeps_its_lock() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let worker = service.start("worker").await;
    let held = db.sql(HOLDER).await;
    let process = worker.pid();

    // Nothing can read the sources, so the fetching cannot end for a while:
    // longer than the database keeps a quiet connection.
    let blocked = db.sql_within(
        "BEGIN; LOCK TABLE heya.sources IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(45); COMMIT",
        Duration::from_secs(60),
    );
    let stopping = async {
        sleep(Duration::from_secs(1)).await;
        assert_eq!(unsafe { libc::kill(process as i32, libc::SIGTERM) }, 0);
        sleep(Duration::from_secs(35)).await;
        db.sql(HOLDER).await
    };
    let (_, later) = tokio::join!(blocked, stopping);
    assert_eq!(
        later, held,
        "the lock was given up with a task still running"
    );
    worker.stop().await;
}

/// The next version changes the database first and takes over then. The old one
/// answers until that moment, unless a change broke off or is not its own.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_version_goes_on_with_a_newer_database() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let server = service.start("serve").await;
    let api = server.api();
    api.get("/health/ready", 200).await;
    db.sql(
        "INSERT INTO heya._sqlx_migrations(version,description,success,checksum,execution_time)
         VALUES(9999,'from tomorrow',true,'\\x00',0)",
    )
    .await;
    api.get("/health/ready", 200).await;
    service.cli(&["migrate"]).await;
    let turn = "UPDATE heya._sqlx_migrations SET success=NOT success WHERE version=9999";
    db.sql(turn).await;
    api.get("/health/ready", 503).await;
    db.sql(turn).await;
    db.sql(
        "UPDATE heya._sqlx_migrations SET checksum='\\x00'
         WHERE version=(SELECT max(version) FROM heya._sqlx_migrations WHERE version<9999)",
    )
    .await;
    api.get("/health/ready", 503).await;
    server.stop().await;
}
