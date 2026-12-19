use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub async fn add(pool: &PgPool, name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 80,
        "use a client name of 1–80 bytes"
    );
    let token = format!(
        "heya_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    sqlx::query("INSERT INTO api_client(name, token_hash) VALUES ($1,$2)")
        .bind(name)
        .bind(hash(&token))
        .execute(pool)
        .await?;
    eprintln!("Save this bearer token now. Only its hash is stored.");
    println!("{token}");
    Ok(())
}

pub async fn revoke(pool: &PgPool, name: &str) -> Result<()> {
    let count = sqlx::query("DELETE FROM api_client WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?
        .rows_affected();
    ensure!(count == 1, "unknown client");
    println!("Access revoked");
    Ok(())
}

pub async fn identify(pool: &PgPool, token: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT id FROM api_client WHERE token_hash = $1")
        .bind(hash(token))
        .fetch_optional(pool)
        .await
}
