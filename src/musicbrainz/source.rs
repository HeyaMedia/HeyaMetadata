//! Fixed origins only. The hourly feed puts a secret in the query string.
//! Never propagate reqwest errors (including source chains) to the CLI.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};

const PUBLIC: &str = "https://data.metabrainz.org/pub/musicbrainz/data/json-dumps";
const API: &str = "https://metabrainz.org/api/musicbrainz";
const SIGNER: &str = "D5E63B4BDCCE195642948684B8FC2375C777580F";
const TOKEN: &str = "HEYA_METADATA_METABRAINZ_TOKEN";
const SMALL: u64 = 64 << 10;
/// The download folders of an import, inside `musicbrainz` of the data folder.
const FOLDER: &str = "import-";

pub(super) struct Source {
    client: Client,
    keyring: PathBuf,
    token: Option<String>,
    directory: Option<PathBuf>,
    spool: bool,
    temporary: tempfile::TempDir,
}

impl Source {
    pub fn new(keyring: PathBuf, directory: Option<PathBuf>, sync: bool) -> Result<Self> {
        let token = if sync && directory.is_none() {
            Some(
                std::env::var(TOKEN)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .context("set HEYA_METADATA_METABRAINZ_TOKEN for sync")?,
            )
        } else {
            None
        };
        let client = crate::loopback::guard(Client::builder().no_proxy())
            .user_agent(concat!("HeyaMetadata/", env!("CARGO_PKG_VERSION")))
            .no_gzip()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            client,
            keyring: keyring.canonicalize().context("open gpgv keyring")?,
            token,
            spool: sync && directory.is_some(),
            directory,
            temporary: {
                // Multi-GB downloads stay in the data directory, not a small /tmp.
                let downloads = crate::storage::dir("musicbrainz");
                std::fs::create_dir_all(&downloads)?;
                tempfile::Builder::new()
                    .prefix(FOLDER)
                    .tempdir_in(downloads)?
            },
        })
    }

    /// Remove the folders that killed imports left. Only the holder of the
    /// import lock may call this: nobody else downloads then.
    pub fn sweep(&self) -> Result<()> {
        let own = self.temporary.path();
        let downloads = own.parent().context("download folder without a parent")?;
        for entry in std::fs::read_dir(downloads)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(FOLDER)
                && entry.file_type()?.is_dir()
                && entry.path() != own
            {
                eprintln!("Removing {}", entry.path().display());
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    async fn file(&self, name: &str, remote: &str, limit: u64) -> Result<Option<PathBuf>> {
        // Another import can have swept the folder while this one slept.
        fs::create_dir_all(self.temporary.path()).await?;
        let path = self.temporary.path().join(name);
        let mut out = fs::File::create(&path).await?;
        if let Some(dir) = &self.directory {
            let file = dir.join(if self.spool { remote } else { name });
            let mut input = match fs::File::open(file).await {
                Err(e) if self.spool && e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                result => result.with_context(|| format!("open {name}"))?,
            };
            ensure!(input.metadata().await?.len() <= limit, "oversized {name}");
            tokio::io::copy(&mut input, &mut out).await?;
        } else {
            let mut request = if let Some(token) = &self.token {
                self.client
                    .get(format!("{API}/{remote}"))
                    .query(&[("token", token)])
            } else {
                self.client.get(format!("{PUBLIC}/{remote}"))
            };
            request = request.timeout(Duration::from_secs(if limit <= SMALL {
                90
            } else {
                12 * 3600
            }));
            let mut res = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("could not fetch {name}"))?;
            if res.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            ensure!(
                res.status() == StatusCode::OK,
                "{name} returned HTTP {}",
                res.status().as_u16()
            );
            ensure!(
                res.content_length().unwrap_or(0) <= limit,
                "oversized {name}"
            );
            let mut total = 0;
            while let Some(chunk) = res
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("interrupted download of {name}"))?
            {
                total += chunk.len() as u64;
                ensure!(total <= limit, "oversized {name}");
                out.write_all(&chunk).await?;
            }
        }
        out.flush().await?;
        Ok(Some(path))
    }

    async fn required(&self, name: &str, remote: &str, limit: u64) -> Result<PathBuf> {
        self.file(name, remote, limit)
            .await?
            .with_context(|| format!("missing {name}"))
    }

    async fn verify(&self, path: &Path, remote: &str) -> Result<()> {
        let name = path.file_name().unwrap().to_string_lossy();
        let sig = self
            .required(&format!("{name}.asc"), &format!("{remote}.asc"), SMALL)
            .await?;
        let keyring = self.keyring.clone();
        let file = path.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            // A scheduled import can inherit every provider key from the worker.
            // The verifier only needs the executable search path and local paths.
            let paths = [
                "PATH",
                "HOME",
                "GNUPGHOME",
                "TMPDIR",
                "TMP",
                "TEMP",
                "SystemRoot",
            ];
            Command::new("gpgv")
                .env_clear()
                .envs(
                    paths
                        .into_iter()
                        .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
                )
                .args(["--status-fd", "1", "--keyring"])
                .arg(keyring)
                .arg(sig)
                .arg(file)
                .output()
        })
        .await?
        .context("run gpgv to verify the MusicBrainz signature")?;
        let status = String::from_utf8_lossy(&result.stdout);
        let signed = status.lines().any(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            fields.starts_with(&["[GNUPG:]", "VALIDSIG", SIGNER])
                && matches!(fields.get(9), Some(&"8" | &"9" | &"10"))
        });
        ensure!(
            result.status.success() && signed,
            "{name} failed MusicBrainz signature verification"
        );
        Ok(())
    }

    pub async fn latest(&self) -> Result<i64> {
        let path = self
            .required("replication-info", "replication-info", SMALL)
            .await?;
        #[derive(serde::Deserialize)]
        struct Info {
            last_packet: String,
        }
        let info: Info = serde_json::from_slice(&fs::read(path).await?)
            .ok()
            .context("invalid replication-info")?;
        let value = info
            .last_packet
            .strip_prefix("replication-")
            .and_then(|s| s.strip_suffix(".tar.bz2"))
            .context("invalid packet name")?;
        value
            .strip_suffix("-v2")
            .unwrap_or(value)
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)
            .context("invalid packet sequence")
    }

    pub async fn packet(&self, sequence: i64, kind: &str) -> Result<Option<PathBuf>> {
        let name = format!("{kind}.tar.xz");
        let remote = format!("json-dumps/json-dump-{sequence}/{name}");
        let Some(path) = self.file(&name, &remote, 2 << 30).await? else {
            return Ok(None);
        };
        self.verify(&path, &remote).await?;
        Ok(Some(path))
    }

    pub async fn inventory(&self) -> Result<Inventory> {
        let date = if self.directory.is_some() {
            String::new()
        } else {
            let path = self.required("LATEST", "LATEST", SMALL).await?;
            let date = fs::read_to_string(path).await?.trim().to_owned();
            ensure!(
                date.len() == 15
                    && date.bytes().enumerate().all(|(i, b)| if i == 8 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }),
                "invalid MusicBrainz snapshot name"
            );
            eprintln!("Snapshot {date}");
            date
        };
        // Full and hourly tarballs have an identical structure. Only accept
        // files in the signed snapshot inventory for removal reconciliation.
        let remote = format!("{date}/SHA256SUMS");
        let path = self.required("SHA256SUMS", &remote, SMALL).await?;
        self.verify(&path, &remote).await?;
        Ok(Inventory {
            date,
            sums: fs::read_to_string(path).await?,
        })
    }

    pub async fn snapshot(&self, inventory: &Inventory, kind: &str) -> Result<PathBuf> {
        let name = format!("{kind}.tar.xz");
        let expected = inventory.checksum(kind)?;
        // A previous job may have already downloaded the large releases file.
        // Never trust the file name alone or unlink an operator's original.
        if self.directory.is_none()
            && let Some(cache) = std::env::var_os("HEYA_METADATA_MUSICBRAINZ_CACHE_DIR")
        {
            let file = PathBuf::from(cache).join(&name);
            let path = self.temporary.path().join(&name);
            if fs::symlink_metadata(&file)
                .await
                .is_ok_and(|m| m.is_file() && m.len() <= 64 << 30)
                && fs::hard_link(file, &path).await.is_ok()
            {
                if checksum(&path).await? == expected {
                    eprintln!("Reusing verified {name}");
                    return Ok(path);
                }
                fs::remove_file(path).await?;
            }
        }
        let path = self
            .required(&name, &format!("{}/{name}", inventory.date), 64 << 30)
            .await?;
        if checksum(&path).await? != expected {
            bail!("{name} failed SHA-256 verification")
        }
        Ok(path)
    }
}

async fn checksum(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let len = f.read(&mut buffer).await?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    Ok(hex::encode(hash.finalize()))
}

pub(super) struct Inventory {
    pub(super) date: String,
    sums: String,
}

impl Inventory {
    /// The SHA-256 of the archive of a type.
    pub(super) fn checksum(&self, kind: &str) -> Result<&str> {
        let name = format!("{kind}.tar.xz");
        self.sums
            .lines()
            .find_map(|line| {
                let (hash, file) = line.split_once(' ')?;
                (file.trim().trim_start_matches('*') == name).then_some(hash)
            })
            .with_context(|| format!("missing {name} in signed inventory"))
    }
}
