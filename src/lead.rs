//! One process at a time works the queue, and one the schedule, of a database.
//! Two workers would each keep the providers' limits for themselves and so ask
//! twice as fast. A process holds an advisory lock for each of its roles, on one
//! connection of its own, and runs the role only while that connection lives.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::Result;
use sqlx::{ConnectOptions, PgConnection, PgPool};
use tokio::{task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;

/// The keys of the two locks: "HEYAMD" and the role.
const WORKER: i64 = 0x4845_5941_4d44_0001;
const CRON: i64 = 0x4845_5941_4d44_0002;
/// For a worker of some providers only, beside the one of all others.
const SOME: i64 = 0x4845_5941_4d44_0003;
const RETRY: Duration = Duration::from_secs(2);
/// A swap of processes is over by then: only a longer wait is told of.
const TELL_AFTER: Duration = Duration::from_secs(5);
/// How often the connection of the locks is asked, and how long for an answer.
const BEAT: Duration = Duration::from_secs(5);
const PATIENCE: Duration = Duration::from_secs(10);

static WORKS_HERE: AtomicBool = AtomicBool::new(false);

/// Where the worker of this database is, for the status page.
pub(crate) async fn worker(pool: &PgPool) -> sqlx::Result<&'static str> {
    if WORKS_HERE.load(Ordering::Relaxed) {
        return Ok("here");
    }
    Ok(match holder(pool, WORKER).await? {
        Some(_) => "elsewhere",
        None => "nowhere",
    })
}

/// Run the roles for as long as their locks are held, and take them again after
/// the connection was lost.
pub(crate) async fn run(
    pool: PgPool,
    stop: CancellationToken,
    worker: bool,
    cron: bool,
) -> Result<()> {
    let some = worker && !crate::movies::only().is_empty();
    let keys: Vec<i64> = [(worker && !some, WORKER), (some, SOME), (cron, CRON)]
        .into_iter()
        .filter_map(|(wanted, key)| wanted.then_some(key))
        .collect();
    while let Some(mut held) = take(&pool, &stop, &keys).await {
        WORKS_HERE.store(worker && !some, Ordering::Relaxed);
        let turn = stop.child_token();
        let mut tasks = JoinSet::<Result<()>>::new();
        if worker {
            tasks.spawn(crate::jobs::work(pool.clone(), turn.clone()));
        }
        if worker && !some {
            tasks.spawn(crate::edge::work(pool.clone(), turn.clone()));
        }
        if cron {
            tasks.spawn(crate::scheduler::run(pool.clone(), turn.clone()));
        }
        let mut ended = None;
        let mut lost = loop {
            tokio::select! {
                () = turn.cancelled() => break false,
                joined = tasks.join_next() => {
                    ended = joined;
                    break false;
                }
                () = tokio::time::sleep(BEAT) => {
                    if !alive(&mut held).await {
                        tracing::warn!("lost the work lock; taking no more jobs");
                        break true;
                    }
                }
            }
        };
        turn.cancel();
        WORKS_HERE.store(false, Ordering::Relaxed);
        // The locks stay ours while a task may still work: the database gives
        // them up when their connection is quiet for too long.
        loop {
            tokio::select! {
                joined = tasks.join_next() => {
                    let Some(joined) = joined else { break };
                    match joined? {
                        Err(error) if lost => {
                            tracing::warn!("a role ended without the lock: {error:#}");
                        }
                        other => other?,
                    }
                }
                () = tokio::time::sleep(BEAT), if !lost => {
                    if !alive(&mut held).await {
                        tracing::warn!("lost the work lock while the roles ended");
                        lost = true;
                    }
                }
            }
        }
        if let Some(joined) = ended {
            return joined?;
        }
        if !lost {
            break;
        }
    }
    Ok(())
}

/// The connection that holds every lock of `keys`, once nobody else does.
/// None: the process stops.
async fn take(pool: &PgPool, stop: &CancellationToken, keys: &[i64]) -> Option<PgConnection> {
    let started = Instant::now();
    let mut told = false;
    let mut connection = None;
    loop {
        let tried = async {
            if connection.is_none() {
                connection = Some(connect(pool).await?);
            }
            let held = connection.as_mut().expect("just made");
            try_all(held, keys).await
        };
        match timeout(PATIENCE, tried).await {
            Ok(Ok(true)) => return connection,
            Ok(Ok(false)) => {
                if !told && started.elapsed() >= TELL_AFTER {
                    told = true;
                    tell(pool, keys).await;
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not ask for the work lock");
                connection = None;
            }
            Err(_) => connection = None,
        }
        tokio::select! {
            () = stop.cancelled() => return None,
            () = tokio::time::sleep(RETRY) => {}
        }
    }
}

async fn connect(pool: &PgPool) -> sqlx::Result<PgConnection> {
    let mut connection = (*pool.connect_options())
        .clone()
        .application_name(&format!("heya-metadata worker {}", std::process::id()))
        .connect()
        .await?;
    // The server gives the lock up by itself when this end goes quiet: a
    // machine that fell asleep, or a process that hangs, does not keep it.
    sqlx::raw_sql(
        "SET tcp_keepalives_idle=10;
         SET tcp_keepalives_interval=5;
         SET tcp_keepalives_count=3;
         SET idle_session_timeout='30s'",
    )
    .execute(&mut connection)
    .await?;
    Ok(connection)
}

/// All of the locks, or none.
async fn try_all(connection: &mut PgConnection, keys: &[i64]) -> sqlx::Result<bool> {
    for (taken, key) in keys.iter().enumerate() {
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *connection)
            .await?;
        if !got {
            for key in &keys[..taken] {
                sqlx::query("SELECT pg_advisory_unlock($1)")
                    .bind(key)
                    .execute(&mut *connection)
                    .await?;
            }
            return Ok(false);
        }
    }
    Ok(true)
}

async fn alive(connection: &mut PgConnection) -> bool {
    let asked = sqlx::query("SELECT 1").execute(connection);
    matches!(timeout(PATIENCE, asked).await, Ok(Ok(_)))
}

/// Who holds a lock: the name of its connection, its address and since when.
async fn holder(pool: &PgPool, key: i64) -> sqlx::Result<Option<(String, String, String)>> {
    sqlx::query_as(
        "SELECT a.application_name, coalesce(host(a.client_addr),'this machine'),
            to_char(a.backend_start,'YYYY-MM-DD HH24:MI:SS TZ')
         FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid
         WHERE l.locktype='advisory' AND l.granted AND l.objsubid=1
            AND l.database=(SELECT oid FROM pg_database WHERE datname=current_database())
            AND (l.classid::bigint<<32 | l.objid::bigint)=$1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
}

async fn tell(pool: &PgPool, keys: &[i64]) {
    for key in keys {
        if let Ok(Some((name, address, since))) = holder(pool, *key).await {
            tracing::warn!(
                holder = %name,
                %address,
                %since,
                "another process holds the work lock; this one runs no job and no schedule, and waits"
            );
            return;
        }
    }
}
