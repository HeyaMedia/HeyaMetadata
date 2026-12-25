use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

use super::fixtures::Movies;
use super::support::{Postgres, Service, eventually};

fn duration(variable: &str, default: u64) -> Duration {
    let seconds = std::env::var(variable).ok().map_or(default, |value| {
        value
            .parse::<u64>()
            .unwrap_or_else(|_| panic!("{variable} must be a whole number of seconds"))
    });
    Duration::from_secs(seconds.max(1))
}

async fn sample_processes(worker: u32, server: u32) -> Vec<Value> {
    let processes = format!("{worker},{server}");
    let output = timeout(
        Duration::from_secs(5),
        Command::new("ps")
            .args(["-p", &processes, "-o", "pid=,rss=,time="])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .expect("run ps");
    assert!(output.status.success());
    let mut samples = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            assert_eq!(fields.len(), 3, "{line}");
            (
                fields[0].parse::<u32>().unwrap(),
                fields[1].parse::<u64>().unwrap(),
                fields[2].to_owned(),
            )
        })
        .collect::<Vec<_>>();
    samples.sort_by_key(|sample| sample.0);
    assert_eq!(samples.len(), 2);
    assert!(
        samples
            .iter()
            .all(|(pid, _, _)| [worker, server].contains(pid))
    );
    samples
        .into_iter()
        .map(|(pid, rss, cpu)| json!({"pid": pid, "rss_kib": rss, "cpu": cpu}))
        .collect()
}

/// The jobs that are left, the newest change and the sources that are left.
const WORK: &str = "SELECT count(*) FILTER(WHERE state IN ('running','available','scheduled')),
    (SELECT last_change FROM service), (SELECT count(*) FROM sources WHERE state IN ('waiting','running'))
    FROM river_job";

#[tokio::test]
#[ignore = "opt-in idle measurement, requires Docker and disposable PostgreSQL"]
async fn idle_activity() {
    let run_for = duration("HEYA_IDLE_SECONDS", 1800);
    let interval = duration("HEYA_IDLE_INTERVAL", 300);
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone());
    service.cli(&["migrate"]).await;
    let worker = service.start("worker").await;
    let server = service.start("serve").await;
    service.cli(&["movie", "ensure", "603"]).await;
    eventually("movie publication", async || {
        (service.json(&["movie", "explain", "603"]).await["state"] == "ready").then_some(())
    })
    .await;
    // A movie is ready before its other providers have answered. Idle begins
    // when nothing is left and two looks in a row find the same.
    let mut before = None;
    let (quiet_jobs, quiet_calls) = eventually("the queue to run empty", async || {
        let now = (db.sql(WORK).await, fixture.paths().values().sum::<usize>());
        sleep(Duration::from_secs(2)).await;
        let quiet = now.0.starts_with("0|") && now.0.ends_with("|0") && before == Some(now.clone());
        before = Some(now.clone());
        quiet.then_some(now)
    })
    .await;
    let start = Instant::now();
    loop {
        let transactions = pg
            .maintenance()
            .sql("SELECT xact_commit+xact_rollback FROM pg_stat_database WHERE datname='metadata'")
            .await;
        let jobs = db.sql(WORK).await;
        let elapsed = start.elapsed();
        let calls: usize = fixture.paths().values().sum();
        println!(
            "{}",
            json!({
                "seconds": elapsed.as_secs_f64().round() as u64,
                "processes": sample_processes(worker.pid(), server.pid()).await,
                "transactions": transactions.parse::<u64>().unwrap(),
                "active_jobs_head_pending": jobs,
                "calls": calls,
            })
        );
        assert_eq!(calls, quiet_calls, "{:?}", fixture.paths());
        assert_eq!(jobs, quiet_jobs);
        if elapsed >= run_for {
            break;
        }
        sleep(interval.min(run_for - elapsed)).await;
    }
    server.stop().await;
    worker.stop().await;
}
