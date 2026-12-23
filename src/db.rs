use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{
    PgPool,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};

static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

// Change-feed entries wait in a table of the session until commit. A deferred
// trigger then numbers them under the stream row lock, which lasts until the
// commit is done. A reader that saw a position can never later miss a smaller
// one. The objects are temporary, so other releases never see them.
const PENDING_CHANGES: &str = "
CREATE TEMPORARY TABLE pending_change(
    entity_id uuid NOT NULL, language text NOT NULL, revision bigint NOT NULL,
    action text NOT NULL, target uuid
) ON COMMIT DELETE ROWS;
CREATE FUNCTION pg_temp.number_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE position bigint;
BEGIN
    UPDATE stream SET head=head+1 RETURNING head INTO position;
    INSERT INTO catalog_change(seq,entity_id,language,revision,action,target)
        VALUES (position,NEW.entity_id,NEW.language,NEW.revision,NEW.action,NEW.target);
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
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::raw_sql(PENDING_CHANGES).execute(conn).await?;
                Ok(())
            })
        })
        .connect_with(
            // Statements are short and have many parts. Compiling them takes
            // longer than running them.
            url.parse::<PgConnectOptions>()?.options([("jit", "off")]),
        )
        .await
        .context("connect to PostgreSQL")
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    // SQLx checks migration checksums before River touches a different service's database.
    MIGRATIONS.run(pool).await?;
    PostgresMigrator::new(pool.clone()).migrate_up().await?;
    ready(pool).await
}

pub async fn ready(pool: &PgPool) -> Result<()> {
    let owner: String = sqlx::query_scalar("SELECT service FROM service_identity")
        .fetch_one(pool)
        .await?;
    ensure!(owner == crate::NAME, "wrong service database");
    let installed: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?;
    ensure!(
        MIGRATIONS
            .iter()
            .map(|m| (m.version, m.checksum.as_ref(), true))
            .eq(installed
                .iter()
                .map(|(id, hash, ok)| (*id, hash.as_slice(), *ok))),
        "database migrations differ from this binary"
    );
    let river = PostgresMigrator::new(pool.clone()).validate(None).await?;
    ensure!(river.is_valid(), "River migrations pending");
    Ok(())
}
