use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, PgPool,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};

static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

/// The schema with every table of the service. Nothing else is on the path.
const SCHEMA: &str = "heya";

// Change-feed entries wait in a table of the session until commit. A deferred
// trigger then numbers them under the row lock of `service`, which lasts until
// the commit is done. A reader that saw a position can never later miss a
// smaller one. The objects are temporary, so other releases never see them.
const PENDING_CHANGES: &str = "
CREATE TEMPORARY TABLE pending_change(
    item_uuid uuid NOT NULL, action text NOT NULL, merged_into uuid
) ON COMMIT DELETE ROWS;
CREATE FUNCTION pg_temp.number_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE position bigint;
BEGIN
    UPDATE service SET last_change=last_change+1 RETURNING last_change INTO position;
    INSERT INTO changes(id,item_uuid,action,merged_into)
        VALUES (position,NEW.item_uuid,NEW.action,NEW.merged_into);
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER number_change AFTER INSERT ON pending_change
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION pg_temp.number_change();
";

pub async fn connect() -> Result<PgPool> {
    let url = env::var("HEYA_METADATA_DATABASE_URL")
        .context("set HEYA_METADATA_DATABASE_URL to a dedicated PostgreSQL database")?;
    PgPoolOptions::new()
        // Sixteen workers can each hold one while waiting for a lock, beside
        // two dozen requests of one client.
        .max_connections(40)
        .acquire_timeout(Duration::from_secs(5))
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
        .connect_with(
            // Statements are short and have many parts. Compiling them takes
            // longer than running them.
            url.parse::<PgConnectOptions>()?.options([
                ("jit", "off"),
                // The data is on NVMe, where a random read costs hardly more.
                ("random_page_cost", "1.1"),
                ("effective_cache_size", "20GB"),
                ("search_path", SCHEMA),
            ]),
        )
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

/// How long a small read may take before it is asked again.
const PATIENCE: Duration = Duration::from_millis(80);

/// The first answer to a small read. A lost packet holds up one connection for
/// 200 ms and more, so a second one asks the same when the first is late. Only
/// for statements that read a few pages: a slow one would then run twice.
pub(crate) async fn first<T, F>(ask: impl Fn() -> F) -> sqlx::Result<T>
where
    F: Future<Output = sqlx::Result<T>>,
{
    let one = ask();
    tokio::pin!(one);
    tokio::select! {
        answer = &mut one => return answer,
        () = tokio::time::sleep(PATIENCE) => {}
    }
    tokio::select! {
        answer = &mut one => answer,
        answer = ask() => answer,
    }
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
    ensure!(
        MIGRATIONS
            .iter()
            .map(|m| (m.version, m.checksum.as_ref(), true))
            .eq(installed
                .iter()
                .map(|(id, hash, ok)| (*id, hash.as_slice(), *ok))),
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
