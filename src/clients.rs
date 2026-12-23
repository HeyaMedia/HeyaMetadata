use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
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
    sqlx::query("INSERT INTO clients(name, token_hash) VALUES ($1,$2)")
        .bind(name)
        .bind(hash(&token))
        .execute(pool)
        .await?;
    eprintln!("Save this bearer token now. Only its hash is stored.");
    println!("{token}");
    Ok(())
}

pub async fn revoke(pool: &PgPool, name: &str) -> Result<()> {
    let count = sqlx::query("DELETE FROM clients WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?
        .rows_affected();
    ensure!(count == 1, "unknown client");
    println!("Access revoked");
    Ok(())
}

/// Clients seen lately, by the hash of their token. A revoked one can go on
/// for this long.
const REMEMBERED: Duration = Duration::from_secs(30);
static SEEN: LazyLock<Mutex<HashMap<Vec<u8>, (Uuid, Instant)>>> = LazyLock::new(Mutex::default);

pub async fn identify(pool: &PgPool, token: &str) -> sqlx::Result<Option<Uuid>> {
    let key = hash(token).to_vec();
    {
        let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|_, (_, at)| at.elapsed() < REMEMBERED);
        if let Some((id, _)) = seen.get(&key) {
            return Ok(Some(*id));
        }
    }
    let id: Option<Uuid> = sqlx::query_scalar("SELECT id FROM clients WHERE token_hash = $1")
        .bind(&key)
        .fetch_optional(pool)
        .await?;
    if let Some(id) = id {
        SEEN.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, (id, Instant::now()));
    }
    Ok(id)
}
