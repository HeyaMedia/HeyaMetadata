use std::{collections::HashMap, env, sync::LazyLock, time::Duration};

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, PgPool,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};

/// The next version migrates the database while this one still answers, so this
/// one goes on, and can start again, with migrations that it does not know.
static MIGRATIONS: LazyLock<Migrator> = LazyLock::new(|| {
    let mut known = sqlx::migrate!("./migrations");
    known.set_ignore_missing(true);
    known
});

/// The schema with every table of the service. Nothing else is on the path.
const SCHEMA: &str = "heya";

// Change-feed entries wait in a table of the session until commit. A deferred
// trigger then numbers them under the row lock of `service`, which lasts until
// the commit is done. A reader that saw a position can never later miss a
// smaller one. The objects are temporary, so other releases never see them.
const PENDING_CHANGES: &str = include_str!("pending_changes.sql");

fn options() -> Result<PgConnectOptions> {
    let url = env::var("HEYA_METADATA_DATABASE_URL")
        .context("set HEYA_METADATA_DATABASE_URL to a dedicated PostgreSQL database")?;
    // Statements are short and have many parts. Compiling them takes longer
    // than running them.
    Ok(url.parse::<PgConnectOptions>()?.options([
        ("jit", "off"),
        // The data is on NVMe, where a random read costs hardly more.
        ("random_page_cost", "1.1"),
        ("effective_cache_size", "20GB"),
        ("search_path", SCHEMA),
    ]))
}

/// A few connections for guests: they can only read, and a statement that
/// takes long is ended.
pub(crate) fn reader(connections: u32) -> Result<PgPool> {
    Ok(PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(options()?.options([
            ("default_transaction_read_only", "on"),
            ("statement_timeout", "10s"),
        ])))
}

pub async fn connect() -> Result<PgPool> {
    PgPoolOptions::new()
        // Sixteen workers can each hold one while waiting for a lock, beside
        // the requests. Those beyond wait here for a moment.
        .max_connections(56)
        .acquire_timeout(Duration::from_secs(20))
        // SQLx asks each connection whether it lives before it hands it out.
        // That trip doubles the wait of a short statement, so only ask after
        // a pause.
        .test_before_acquire(false)
        .before_acquire(|conn, meta| {
            Box::pin(async move {
                if meta.idle_for > Duration::from_secs(30) {
                    sqlx::Connection::ping(conn).await?;
                }
                Ok(true)
            })
        })
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::raw_sql(PENDING_CHANGES).execute(conn).await?;
                Ok(())
            })
        })
        .connect_with(options()?)
        .await
        .context("connect to PostgreSQL")
}

/// Refresh what PostgreSQL knows about the tables that changed since the last
/// time, and give back the space of deleted rows. PostgreSQL does this by itself
/// only after a tenth of a table has changed, so a big import can plan with old
/// numbers for weeks. Reading and writing go on meanwhile.
pub(crate) async fn tidy(pool: &PgPool) -> Result<()> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relid::regclass::text FROM pg_stat_user_tables
         WHERE schemaname=current_schema() AND (
            n_mod_since_analyze>1000+n_live_tup*0.02
            OR n_dead_tup>1000+n_live_tup*0.05
            OR n_ins_since_vacuum>1000+n_live_tup*0.05
            OR (n_live_tup>0 AND last_analyze IS NULL AND last_autoanalyze IS NULL))
         ORDER BY n_live_tup",
    )
    .fetch_all(pool)
    .await?;
    if tables.is_empty() {
        return Ok(());
    }
    // Reading a big table takes its time, so these are not slow statements.
    let options = (*pool.connect_options()).clone();
    let mut db = options.disable_statement_logging().connect().await?;
    for table in tables {
        // One that is busy, or gone, waits for the next time.
        if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(format!(
            "VACUUM (ANALYZE,SKIP_LOCKED) {table}"
        )))
        .execute(&mut db)
        .await
        {
            tracing::warn!(%table,%error,"could not refresh a table's statistics");
        }
    }
    db.close().await?;
    Ok(())
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    // SQLx checks migration checksums before River touches a different service's database.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE SCHEMA IF NOT EXISTS {SCHEMA}"
    )))
    .execute(pool)
    .await?;
    MIGRATIONS.run(pool).await?;
    PostgresMigrator::new(pool.clone()).migrate_up().await?;
    ready(pool).await
}

pub async fn ready(pool: &PgPool) -> Result<()> {
    let owner = sqlx::query_scalar::<_, String>("SELECT name FROM service").fetch_one(pool);
    let installed = sqlx::query_as::<_, (i64, Vec<u8>, bool)>(
        "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool);
    let migrator = PostgresMigrator::new(pool.clone());
    let (owner, installed, river) = tokio::join!(owner, installed, migrator.validate(None));
    // In this order, so that another service's database is named first.
    ensure!(owner? == crate::NAME, "wrong service database");
    let installed = installed?;
    let applied: HashMap<i64, &[u8]> = installed
        .iter()
        .map(|(id, hash, _)| (*id, hash.as_slice()))
        .collect();
    ensure!(
        installed.iter().all(|(_, _, ok)| *ok)
            && MIGRATIONS
                .iter()
                .all(|m| applied.get(&m.version) == Some(&m.checksum.as_ref())),
        "database migrations differ from this binary"
    );
    let river = river?;
    ensure!(river.is_valid(), "River migrations pending");
    Ok(())
}

/// Run a file of SQL, one step at a time. A step starts with `-- step: name`
/// and commits by itself. The rows of a step that starts with SELECT are printed.
pub async fn run_file(pool: &PgPool, path: &std::path::Path) -> Result<()> {
    let text = tokio::fs::read_to_string(path).await?;
    ensure!(
        text.contains("-- step: "),
        "the file has no `-- step: name`"
    );
    let mut conn = pool.acquire().await?;
    for step in text.split("-- step: ").skip(1) {
        let (name, sql) = step.split_once('\n').context("step without SQL")?;
        let sql = sql.trim().trim_end_matches(';');
        let started = std::time::Instant::now();
        let mut count = 0;
        if sql.starts_with("EXPLAIN") {
            let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
                .fetch_all(pool)
                .await
                .with_context(|| name.to_owned())?;
            println!("{name}\n{}", plan.join("\n"));
            continue;
        }
        if sql.starts_with("SELECT") {
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT row_to_json(x)::text FROM ({sql}) x"
            )))
            .fetch_all(&mut *conn)
            .await
            .with_context(|| name.to_owned())?;
            for row in rows {
                println!("  {row}");
            }
        } else {
            count = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                .execute(&mut *conn)
                .await
                .with_context(|| name.to_owned())?
                .rows_affected();
        }
        println!(
            "{name} · {count} rows · {:.1} s",
            started.elapsed().as_secs_f32()
        );
    }
    Ok(())
}
