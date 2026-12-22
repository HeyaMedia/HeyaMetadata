//! Numbered ClickHouse migrations. An applied file never changes. Add the
//! next number instead.
use super::ClickHouse;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const FILES: &[(u32, &str)] = &[
    (1, include_str!("schema/0001_musicbrainz.sql")),
    (2, include_str!("schema/0002_genre_notes.sql")),
    (3, include_str!("schema/0003_drop_musicbrainz_json.sql")),
    (4, include_str!("schema/0004_catalog_credits.sql")),
    (5, include_str!("schema/0005_catalog_point_lookups.sql")),
];

pub(crate) async fn run(db: &ClickHouse) -> Result<()> {
    // Migrations can read the catalogue, also in a database that is still empty.
    super::catalog::init(db).await?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS heya_schema (version UInt32, checksum String,
            applied DateTime DEFAULT now()) ENGINE=MergeTree ORDER BY version",
        vec![],
    )
    .await?;
    let applied = db
        .query(
            "SELECT version,checksum FROM heya_schema ORDER BY version FORMAT TSV",
            &[],
            vec![],
        )
        .await?;
    let applied: BTreeMap<u32, &str> = applied
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(version, sum)| Ok((version.parse()?, sum)))
        .collect::<Result<_>>()?;
    for &(version, sql) in FILES {
        let sum = hex::encode(Sha256::digest(sql));
        if let Some(saved) = applied.get(&version) {
            ensure!(*saved == sum, "ClickHouse migration {version} has changed");
            continue;
        }
        let clean: String = sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        for statement in clean.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            // A migration that stopped halfway continues with what is missing.
            let statement = statement.replacen("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS ", 1);
            db.execute(&statement, vec![])
                .await
                .with_context(|| format!("ClickHouse migration {version}"))?;
        }
        db.execute(
            &format!("INSERT INTO heya_schema (version,checksum) VALUES ({version},'{sum}')"),
            vec![],
        )
        .await?;
        eprintln!("Applied ClickHouse migration {version}");
    }
    Ok(())
}
