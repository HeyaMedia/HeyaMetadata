//! The cumulative allowances of providers that have one. The worker charges a
//! request as it admits it, so one that fails or crashes still counts.
use anyhow::{Result, ensure};
use sqlx::PgPool;

/// Every budget with what is left of it, as a query.
pub(crate) const USAGE: &str = "
    SELECT b.provider,b.period,b.allowance,coalesce(u.used,0) AS used,
        greatest(b.allowance-coalesce(u.used,0),0) AS remaining,u.oldest
    FROM provider_budgets b LEFT JOIN LATERAL (
        SELECT sum(c.count)::int AS used,min(c.started_at) AS oldest FROM provider_charges c
        WHERE c.provider=b.provider AND c.started_at>=CASE b.period
            WHEN 'rolling_day' THEN now()-interval '24 hours'
            ELSE date_trunc('month',now(),'UTC') END) u ON true";

pub(crate) async fn set(pool: &PgPool, provider: &str, limit: i32) -> Result<()> {
    ensure!(limit > 0, "expected a positive allowance");
    let result = sqlx::query("UPDATE provider_budgets SET allowance=$2 WHERE provider=$1")
        .bind(provider)
        .bind(limit)
        .execute(pool)
        .await?;
    ensure!(
        result.rows_affected() == 1,
        "provider has no cumulative quota"
    );
    Ok(())
}
