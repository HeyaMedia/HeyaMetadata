//! Caller holds the provider_gate row lock until the worker claim commits.
//! A committed start always consumes quota, including timeouts and crashes.
use crate::catalog::Tx;
use anyhow::{Result, ensure};
use sqlx::PgPool;

pub(crate) async fn exhausted(tx: &mut Tx<'_>, provider: &str) -> sqlx::Result<bool> {
    if !matches!(provider, "anidb" | "omdb" | "lastfm" | "youtube") {
        return Ok(false);
    }
    // Use a separate statement after acquiring the gate, so another worker's
    // last committed charge is visible under READ COMMITTED.
    sqlx::query_scalar("SELECT remaining=0 FROM provider_usage WHERE provider=$1")
        .bind(provider)
        .fetch_one(&mut **tx)
        .await
}

pub(crate) async fn reserve(tx: &mut Tx<'_>, provider: &str) -> sqlx::Result<bool> {
    if !matches!(provider, "anidb" | "omdb" | "lastfm" | "youtube") {
        return Ok(true);
    }
    if exhausted(tx, provider).await? {
        return Ok(false);
    }
    sqlx::query("INSERT INTO provider_charge(provider,bucket)
        SELECT provider,CASE period WHEN 'utc_month' THEN date_trunc('month',now(),'UTC') ELSE now() END
        FROM provider_budget WHERE provider=$1
        ON CONFLICT(provider,bucket) DO UPDATE SET starts=provider_charge.starts+1")
        .bind(provider).execute(&mut **tx).await?;
    Ok(true)
}

pub(crate) async fn set(pool: &PgPool, provider: &str, limit: i32) -> Result<()> {
    ensure!(limit > 0, "expected a positive allowance");
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT provider FROM provider_gate WHERE provider=$1 FOR UPDATE")
        .bind(provider)
        .fetch_one(&mut *tx)
        .await?;
    let result = sqlx::query("UPDATE provider_budget SET allowance=$2 WHERE provider=$1")
        .bind(provider)
        .bind(limit)
        .execute(&mut *tx)
        .await?;
    ensure!(
        result.rows_affected() == 1,
        "provider has no cumulative quota"
    );
    tx.commit().await?;
    Ok(())
}
