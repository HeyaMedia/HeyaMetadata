//! The published versions of the server and the app, as GitHub has them. The
//! last good answer stays in memory and in the data directory, so the pages
//! work when GitHub does not, and no visitor's browser asks GitHub.
use crate::storage;
use anyhow::{Context, Result, ensure};
use axum::http::{StatusCode, header};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, RwLock},
    time::Duration,
};

pub(super) const HOME: &str = "https://github.com/HeyaMedia";
const API: &str = "https://api.github.com/repos/HeyaMedia";
const EVERY: Duration = Duration::from_secs(900);
/// Larger answers are not read. A hundred releases take about 2 MB.
const LIMIT: usize = 16 << 20;
/// The form of the saved file. An older one is read from GitHub again.
const FORM: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Server,
    App,
}

impl Part {
    pub(super) const ALL: [Self; 2] = [Self::Server, Self::App];
    pub(super) fn repository(self) -> &'static str {
        match self {
            Self::Server => "HeyaServer",
            Self::App => "HeyaClient",
        }
    }
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::App => "app",
        }
    }
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Server => "Heya Server",
            Self::App => "Heya app",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Release {
    pub version: String,
    /// `2026-12-27T16:08:27Z`.
    pub published: String,
    pub notes: String,
    pub files: Vec<File>,
}

impl Release {
    pub(super) fn day(&self) -> String {
        day(&self.published)
    }
    pub(super) fn file(&self, wanted: &str) -> Option<&File> {
        self.files.iter().find(|file| file.name == wanted)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct File {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Releases {
    form: u32,
    etag: Option<String>,
    /// The newest first.
    pub all: Vec<Release>,
}

impl Releases {
    pub(super) fn newest(&self) -> Option<&Release> {
        self.all.first()
    }
    /// The newest one that can be downloaded. GitHub shows a release before
    /// its files are complete.
    pub(super) fn ready(&self) -> Option<&Release> {
        self.all
            .iter()
            .find(|release| release.file("SHA256SUMS").is_some())
    }
}

static KNOWN: LazyLock<[RwLock<Arc<Releases>>; 2]> = LazyLock::new(Default::default);

pub(super) fn of(part: Part) -> Arc<Releases> {
    KNOWN[part as usize]
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn put(part: Part, releases: Releases) {
    *KNOWN[part as usize]
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Arc::new(releases);
}

/// Where the releases are asked for: `HEYA_METADATA_RELEASES`, `off` for
/// nowhere. Tests with made-up providers ask nobody unless they say so.
fn source() -> Option<String> {
    match std::env::var("HEYA_METADATA_RELEASES") {
        Ok(set) if set == "off" => None,
        Ok(set) if !set.is_empty() => Some(set.trim_end_matches('/').to_owned()),
        _ if std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some() => None,
        _ => Some(API.into()),
    }
}

/// Keep the releases up to date for as long as the process serves the website.
pub(crate) async fn follow() {
    let dir = storage::dir("releases");
    for part in Part::ALL {
        if let Some(saved) = read(&file(&dir, part)).await {
            put(part, saved);
        }
    }
    let Some(source) = source() else { return };
    let client = match crate::loopback::guard(reqwest::Client::builder())
        .user_agent("heya-metadata")
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => return tracing::warn!(%error, "could not prepare to read the releases"),
    };
    let mut failures = 0u32;
    loop {
        let mut failed = false;
        for part in Part::ALL {
            match ask(&client, &source, part, of(part).etag.as_deref()).await {
                Ok(Some(releases)) => {
                    if let Err(error) = write(&file(&dir, part), &releases).await {
                        tracing::warn!("could not save the releases: {error:#}");
                    }
                    put(part, releases);
                }
                Ok(None) => {}
                Err(error) => {
                    failed = true;
                    tracing::warn!(
                        repository = part.repository(),
                        "could not read the releases: {error:#}"
                    );
                }
            }
        }
        failures = if failed { failures + 1 } else { 0 };
        // A short trouble is over soon. A longer one is not asked more often.
        let pause = match failures {
            0 => EVERY,
            n => Duration::from_secs(60 << n.min(4)).min(EVERY),
        };
        tokio::time::sleep(pause).await;
    }
}

fn file(dir: &Path, part: Part) -> PathBuf {
    dir.join(format!("{}.json", part.repository()))
}

async fn read(path: &Path) -> Option<Releases> {
    let saved: Releases = serde_json::from_slice(&tokio::fs::read(path).await.ok()?).ok()?;
    (saved.form == FORM).then_some(saved)
}

async fn write(path: &Path, releases: &Releases) -> Result<()> {
    let dir = path.parent().context("no folder")?;
    tokio::fs::create_dir_all(dir).await?;
    // Renamed when complete, so that a stop in between leaves the old one.
    let new = path.with_extension("new");
    tokio::fs::write(&new, serde_json::to_vec(releases)?).await?;
    tokio::fs::rename(&new, path).await?;
    Ok(())
}

/// None: nothing changed since the answer with this tag.
async fn ask(
    client: &reqwest::Client,
    source: &str,
    part: Part,
    etag: Option<&str>,
) -> Result<Option<Releases>> {
    let mut request = client
        .get(format!(
            "{source}/{}/releases?per_page=100",
            part.repository()
        ))
        .header(header::ACCEPT, "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28");
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let mut answer = request.send().await?;
    if answer.status() == StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    ensure!(
        answer.status() == StatusCode::OK,
        "status {}",
        answer.status()
    );
    let etag = answer
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        ensure!(body.len() + chunk.len() <= LIMIT, "the answer is too large");
        body.extend_from_slice(&chunk);
    }
    let all = parse(&body, part)?;
    ensure!(!all.is_empty(), "the answer has no release");
    Ok(Some(Releases {
        form: FORM,
        etag,
        all,
    }))
}

#[derive(Deserialize)]
struct Given {
    tag_name: String,
    published_at: Option<String>,
    body: Option<String>,
    draft: bool,
    prerelease: bool,
    assets: Vec<GivenFile>,
}

#[derive(Deserialize)]
struct GivenFile {
    name: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
    state: Option<String>,
}

fn parse(body: &[u8], part: Part) -> Result<Vec<Release>> {
    let given: Vec<Given> = serde_json::from_slice(body).context("not a list of releases")?;
    let files = format!("{HOME}/{}/releases/download/", part.repository());
    let mut all: Vec<Release> = given
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease && plain(&release.tag_name))
        .filter_map(|release| {
            Some(Release {
                version: release.tag_name.trim_start_matches('v').to_owned(),
                published: release
                    .published_at
                    .filter(|at| at.len() == 20 && at.is_ascii())?,
                notes: release.body.unwrap_or_default().replace("\r\n", "\n"),
                files: release
                    .assets
                    .into_iter()
                    // Every download leads to our own releases and nowhere else.
                    .filter(|file| file.browser_download_url.starts_with(&files))
                    .filter(|file| {
                        file.state
                            .as_deref()
                            .is_none_or(|state| state == "uploaded")
                    })
                    .map(|file| File {
                        sha256: file
                            .digest
                            .and_then(|d| d.strip_prefix("sha256:").map(str::to_owned))
                            .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())),
                        name: file.name,
                        url: file.browser_download_url,
                        size: file.size,
                    })
                    .collect(),
            })
        })
        .collect();
    all.sort_by(|a, b| b.published.cmp(&a.published));
    Ok(all)
}

/// A version as we name them, so that it can stand in an address.
fn plain(tag: &str) -> bool {
    (1..=40).contains(&tag.len())
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// `27 December 2026`.
fn day(published: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let mut parts = published
        .get(..10)
        .unwrap_or_default()
        .splitn(3, '-')
        .map(|part| part.parse::<usize>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(year)), Some(Some(month @ 1..=12)), Some(Some(day))) => {
            format!("{day} {} {year}", MONTHS[month - 1])
        }
        _ => String::new(),
    }
}

/// `53 MB`, as a browser shows a download.
pub(super) fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} kB", bytes.div_ceil(1000)),
        _ => format!("{} MB", (bytes + 500_000) / 1_000_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_finished_releases_with_our_own_files_are_taken() {
        let one = |tag: &str, at: &str, draft: bool, url: &str| {
            serde_json::json!({
                "tag_name": tag, "published_at": at, "body": "a\r\nb", "draft": draft,
                "prerelease": false, "assets": [{
                    "name": "SHA256SUMS", "size": 1, "browser_download_url": url,
                    "digest": format!("sha256:{}", "a".repeat(64)), "state": "uploaded"
                }]
            })
        };
        let good = format!("{HOME}/HeyaClient/releases/download/0.2.0/SHA256SUMS");
        let body = serde_json::json!([
            one(
                "0.1.0",
                "2026-12-01T00:00:00Z",
                false,
                "https://example.org/SHA256SUMS"
            ),
            one("0.2.0", "2026-12-02T00:00:00Z", false, &good),
            one("0.3.0", "2026-12-03T00:00:00Z", true, &good),
            one("\"><script>", "2026-12-04T00:00:00Z", false, &good),
        ]);
        let all = parse(body.to_string().as_bytes(), Part::App).unwrap();
        let versions: Vec<_> = all.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, ["0.2.0", "0.1.0"]);
        assert_eq!(all[0].notes, "a\nb");
        assert_eq!(all[0].day(), "2 December 2026");
        assert!(all[0].files[0].sha256.is_some());
        assert!(all[1].files.is_empty());
        assert_eq!(size(55_842_793), "56 MB");
    }
}
