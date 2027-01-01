//! What an operator does with these sources by hand.

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use sqlx::PgPool;
use std::path::PathBuf;
use uuid::Uuid;

use super::{Read, Reader, canary, public, run, store};
use crate::{movies::Provider, sources};

#[derive(Args)]
pub(crate) struct Sources {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Queue the records of a source for the items in a file, one public ID a line.
    Ask { provider: String, list: PathBuf },
    /// Queue IMVDb and TheAudioDB metadata for one artist by public ID.
    Videos {
        artist: Uuid,
        /// Use one YouTube search credit for additional candidates if due.
        #[arg(long)]
        youtube: bool,
    },
    /// Read the kept answers again, without a request. Do this after a change of its reader.
    Read {
        provider: String,
        /// Print what each answer says, one JSON object a line, and write nothing.
        #[arg(long)]
        show: bool,
    },
    /// Compare its well-known records with what we expect, now.
    Check { provider: String },
    /// Print the refused answers, to mend its reader.
    Refused { provider: String },
    /// Ask a source again that closed itself.
    Open { provider: String },
    /// Show what a source says on every page, from its kept answers. Its terms must allow it.
    Show { provider: String },
    /// Take what a source says off every page again. Its answers stay.
    Hide { provider: String },
    /// Delete everything that came from a source, in small steps.
    Remove { provider: String },
}

fn known(provider: &str) -> Result<&'static dyn Reader> {
    super::reader(provider).with_context(|| format!("{provider} is none of these sources"))
}

impl Sources {
    pub(crate) async fn run(self, pool: &PgPool) -> Result<()> {
        match self.action {
            Action::Videos { artist, youtube } => {
                let queued = super::clips::queue(pool, artist, youtube).await?;
                println!("{queued} video metadata requests queued for {artist}");
            }
            Action::Ask { provider, list } => {
                let reader = known(&provider)?;
                let items = std::fs::read_to_string(&list)
                    .with_context(|| format!("could not read {}", list.display()))?
                    .split_whitespace()
                    .map(|id| Uuid::parse_str(id).with_context(|| format!("{id} is no ID")))
                    .collect::<Result<Vec<_>>>()?;
                store::register(pool, &[reader.provider()]).await?;
                let queued = super::ask(pool, reader, &items).await?;
                println!("{provider} · {queued} of {} queued", items.len());
            }
            Action::Read { provider, show } => read(pool, known(&provider)?, show).await?,
            Action::Check { provider } => {
                let reader = known(&provider)?;
                let client = Provider::from_env()?;
                store::register(pool, &[reader.provider()]).await?;
                for canary in reader.canaries() {
                    let difference = canary::check(pool, &client, reader, &canary).await?;
                    println!(
                        "{} · {}",
                        canary.name,
                        difference.as_deref().unwrap_or("as expected")
                    );
                }
            }
            Action::Refused { provider } => {
                let rows: Vec<(String, String, String, Vec<u8>)> = sqlx::query_as(
                    "SELECT section,key,reason,body FROM refused_answers
                     WHERE provider=$1 ORDER BY id DESC",
                )
                .bind(known(&provider)?.provider())
                .fetch_all(pool)
                .await?;
                for (section, key, reason, body) in rows {
                    let body = sources::unpack(&body)?;
                    let text = String::from_utf8_lossy(&body);
                    let start: String = text.chars().take(2000).collect();
                    println!("{section} {key} · {reason}\n{start}\n");
                }
            }
            Action::Open { provider } => {
                let mut tx = pool.begin().await?;
                run::open(&mut tx, known(&provider)?.provider()).await?;
                tx.commit().await?;
                println!("{provider} · open");
            }
            Action::Show { provider } => {
                let reader = known(&provider)?;
                store::register(pool, &[reader.provider()]).await?;
                public::allow(pool, reader.provider()).await?;
                read(pool, reader, false).await?;
            }
            Action::Hide { provider } => {
                let items = public::hide(pool, known(&provider)?.provider()).await?;
                println!("{provider} · taken off {items} records");
            }
            Action::Remove { provider } => {
                let gone = store::remove(pool, known(&provider)?.provider()).await?;
                println!("{provider} · {gone} answers deleted");
            }
        }
        Ok(())
    }
}

/// Apply the reader to what is kept. A refused answer leaves what is there.
async fn read(pool: &PgPool, reader: &dyn Reader, show: bool) -> Result<()> {
    let (mut after, mut good, mut refused) = (0, 0u64, 0u64);
    loop {
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT s.id,s.key FROM sources s JOIN answers a ON a.source_id=s.id
             WHERE s.provider=$1 AND s.id>$2 ORDER BY s.id LIMIT 200",
        )
        .bind(reader.provider())
        .bind(after)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last() else { break };
        after = last.0;
        for (source, key) in rows {
            let Some(target) = store::target(pool, Uuid::parse_str(&key)?).await? else {
                continue;
            };
            let mut tx = pool.begin().await?;
            let Some(body) = sources::body(&mut tx, source).await? else {
                continue;
            };
            match reader.read(&target, None, &body) {
                Read::Record(record) => {
                    good += 1;
                    if show {
                        println!(
                            "{}",
                            serde_json::json!({"item":key,"section":target.section,
                                "name":target.title,"record":record})
                        );
                    } else {
                        store::record(&mut tx, source, target.item, reader, &record).await?;
                        tx.commit().await?;
                    }
                }
                Read::Broken(why) => {
                    refused += 1;
                    eprintln!("{key} · {why}");
                }
                Read::Missing | Read::Next(_) => {}
            }
        }
    }
    eprintln!("{} · {good} read, {refused} refused", reader.provider());
    Ok(())
}
