//! Where the files come from: the pack repository and our own folder.

use super::pack::{self, Franchise};
use crate::response_body;
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const REPOSITORY: &str = "tjklint/jellyfin-doomsday";
const CLIENT: &str = "MetadataClient/1.0";
const MAX_BYTES: usize = 2 * 1024 * 1024;

include!(concat!(env!("OUT_DIR"), "/viewing_orders.rs"));

/// Our own franchises, from `viewing-orders/`. A broken file is left out.
pub fn own() -> Vec<Franchise> {
    OWN.iter()
        .filter_map(|(file, body)| {
            pack::from_own(body, "viewing-orders")
                .inspect_err(|error| tracing::warn!(file, "broken viewing order file: {error:#}"))
                .ok()
        })
        .collect()
}

/// Changes whenever one of our own files does.
pub fn own_checksum() -> Vec<u8> {
    let mut hash = Sha256::new();
    for (file, body) in OWN {
        for part in [file, body] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
    }
    hash.finalize().to_vec()
}

/// The packs as they were at one commit, which is also how they are kept.
#[derive(Serialize, Deserialize)]
pub struct Packs {
    pub commit: String,
    /// Each file's name and text.
    files: Vec<(String, String)>,
}

impl Packs {
    /// The franchises of the files. A broken one is left out.
    pub fn franchises(&self) -> Vec<Franchise> {
        let source = format!("packs@{}", self.commit);
        self.files
            .iter()
            .filter_map(|(file, body)| {
                pack::from_pack(body.as_bytes(), &source)
                    .inspect_err(|error| tracing::warn!(file, "broken pack: {error:#}"))
                    .ok()
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct Listed {
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client.get(url).send().await?.error_for_status()?;
    response_body::read(response, MAX_BYTES)
        .await
        .map_err(|error| match error {
            response_body::Error::TooLarge => anyhow!("{url} is too large"),
            response_body::Error::Read(error) => error.into(),
        })
}

/// Read the packs, unless they have not changed since the commit `known`.
pub async fn download(known: Option<&str>) -> Result<Option<Packs>> {
    let client = crate::loopback::guard(reqwest::Client::builder().no_proxy())
        .user_agent(CLIENT)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let api = format!("https://api.github.com/repos/{REPOSITORY}");
    let commits: Vec<Commit> = serde_json::from_slice(
        &get(&client, &format!("{api}/commits?path=packs&per_page=1")).await?,
    )?;
    let commit = commits
        .into_iter()
        .next()
        .context("no commit for packs")?
        .sha;
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "not a commit ID"
    );
    if known == Some(commit.as_str()) {
        return Ok(None);
    }
    let listed: Vec<Listed> = serde_json::from_slice(
        &get(&client, &format!("{api}/contents/packs?ref={commit}")).await?,
    )?;
    let mut files = Vec::new();
    for file in listed {
        // The names go into an address, so only plain ones are taken.
        let pack = file.name.strip_suffix(".json").is_some_and(|stem| {
            stem != "schema"
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
        if !pack || file.kind != "file" {
            continue;
        }
        let url = format!(
            "https://raw.githubusercontent.com/{REPOSITORY}/{commit}/packs/{}",
            file.name
        );
        // A download that fails ends the read, so that the commit is not taken
        // as done.
        let body = String::from_utf8_lossy(&get(&client, &url).await?).into_owned();
        files.push((file.name, body));
    }
    ensure!(!files.is_empty(), "no packs at {commit}");
    Ok(Some(Packs { commit, files }))
}

/// Put our files over the packs. Ours wins for the same franchise and order name.
pub fn merge(mut packs: Vec<Franchise>, own: Vec<Franchise>) -> Vec<Franchise> {
    for ours in own {
        let Some(theirs) = packs.iter_mut().find(|pack| pack.key == ours.key) else {
            packs.push(ours);
            continue;
        };
        for order in ours.orders {
            let name = order.name.to_lowercase();
            match theirs
                .orders
                .iter_mut()
                .find(|other| other.name.to_lowercase() == name || other.key == order.key)
            {
                Some(other) => *other = order,
                None => theirs.orders.push(order),
            }
        }
        theirs.name = ours.name;
        theirs.source = format!("{} + {}", ours.source, theirs.source);
        theirs.orders.sort_by_key(|order| order.key != "release");
    }
    packs
}
