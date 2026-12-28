use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Parser, ValueEnum};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Url;
use serde::Deserialize;
use tokio::{process::Command, time::timeout};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Service {
    Backend,
    Metadata,
    MetadataOnce,
    /// Run one metadata command with the shared storage settings.
    MetadataRun,
    /// The request service. It has its own settings and database.
    Heyarr,
}

impl Service {
    pub fn tag(self) -> &'static str {
        match self {
            Service::Backend => "backend",
            Service::Metadata | Service::MetadataOnce | Service::MetadataRun => "metadata",
            Service::Heyarr => "heyarr",
        }
    }
}

#[derive(Parser)]
#[command(about = "Build and reload a Heya development service")]
pub struct Args {
    /// Select a service. Uses standalone metadata when no workspace is given.
    #[arg(value_enum, default_value = "metadata")]
    service: Service,
    /// Run the queue worker instead of HTTP.
    #[arg(long)]
    worker: bool,
    /// Work and migrate the shared database too. The running service does this
    /// otherwise, and stops answering when the database is ahead of it.
    #[arg(long, requires = "workspace", conflicts_with = "worker")]
    work: bool,
    /// Use the combined Heya workspace rooted at this directory.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Run workspace build cache maintenance after each successful build.
    #[arg(long, requires = "workspace")]
    auto_cleanup: bool,
    /// Run this built file instead of building. It starts again after it exits,
    /// and saved code does not restart it.
    #[arg(long, requires = "workspace")]
    binary: Option<PathBuf>,
    /// The metadata command to run, after `--`.
    #[arg(last = true)]
    command: Vec<String>,
}

type Environment = BTreeMap<OsString, OsString>;

pub struct Launch {
    pub service: Service,
    pub root: PathBuf,
    pub manifest_root: PathBuf,
    pub packages: Vec<PathBuf>,
    pub name: &'static str,
    pub auto_cleanup: bool,
    app_env: Environment,
    build_env: Environment,
    worker: bool,
    /// Whether the start brings the database up to date.
    pub migrates: bool,
    arguments: Vec<String>,
    pub fixed: Option<PathBuf>,
}

impl Launch {
    pub async fn configure(args: Args) -> Result<Self> {
        let combined = args.workspace.is_some();
        ensure!(
            combined || args.service == Service::Metadata,
            "selecting this service requires --workspace"
        );
        ensure!(
            !matches!(args.service, Service::MetadataOnce | Service::Heyarr) || !args.worker,
            "this service only serves HTTP"
        );
        ensure!(
            !args.work || args.service == Service::Metadata,
            "--work is for the metadata service"
        );
        ensure!(
            args.binary.is_none()
                || matches!(
                    args.service,
                    Service::Backend | Service::Metadata | Service::MetadataRun
                ),
            "--binary does not run this service"
        );
        let root = match args.workspace {
            Some(path) => path.canonicalize()?,
            None => env::current_dir()?,
        };
        let mut app_env: Environment = env::vars_os().collect();
        let mut build_env = app_env.clone();
        build_env.retain(|key, _| {
            let key = key.to_string_lossy();
            !key.starts_with("HEYA_")
                && !key.starts_with("HEYARR_")
                && !key.starts_with("INFISICAL_")
                && !matches!(&*key, "MAKEFLAGS" | "MFLAGS" | "MAKEOVERRIDES")
        });
        let metadata_dir = if combined {
            root.join("metadata")
        } else {
            root.clone()
        };
        ensure!(
            (args.service == Service::MetadataRun) != args.command.is_empty(),
            "metadata-run needs a command after --, and no other service takes one"
        );
        let data = root.join(".data");
        app_env
            .entry("HEYA_DATA_DIR".into())
            .or_insert_with(|| data.clone().into_os_string());
        app_env
            .entry("HEYA_METADATA_DATA_DIR".into())
            .or_insert_with(|| {
                if combined {
                    data.join("metadata").into_os_string()
                } else {
                    data.clone().into_os_string()
                }
            });

        let heyarr = args.service == Service::Heyarr;
        let shared = combined && args.service != Service::Backend && !heyarr && !args.worker;
        let (manifest_root, packages, name) = if args.service == Service::Backend {
            local_backend(&mut app_env)?;
            let backend = root.join("backend");
            let vendor = backend.join("vendor/metadata");
            (
                root.clone(),
                vec![backend, vendor.join("api"), vendor.join("client")],
                "heya",
            )
        } else if heyarr {
            let own = root.join("heyarr");
            let parts = ["fetch", "names", "rules"].map(|part| own.join(part));
            let packages = std::iter::once(own.clone()).chain(parts).collect();
            (own, packages, "heyarr")
        } else {
            if shared {
                let jobs = args.work || args.service == Service::MetadataRun;
                live_metadata(&mut app_env, jobs).await?;
                // A dump that is already here does not need another download.
                let dump = data.join("metadata/musicbrainz/dump");
                if dump.is_dir() {
                    app_env.insert(
                        "HEYA_METADATA_MUSICBRAINZ_CACHE_DIR".into(),
                        dump.into_os_string(),
                    );
                }
            }
            if args.service == Service::Metadata && !args.worker {
                app_env.insert("HEYA_METADATA_DEV_ASSETS".into(), "1".into());
            }
            let crates = metadata_dir.join("crates");
            (
                metadata_dir.clone(),
                vec![metadata_dir, crates.join("api"), crates.join("client")],
                "heya-metadata",
            )
        };
        Ok(Self {
            service: args.service,
            root,
            manifest_root,
            packages,
            name,
            auto_cleanup: args.auto_cleanup,
            app_env,
            build_env,
            worker: args.worker,
            // HeyArr does that itself when it starts.
            migrates: !heyarr && (!shared || args.work),
            arguments: args.command,
            fixed: args.binary,
        })
    }

    pub fn build_command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(&self.build_env)
            .current_dir(&self.root)
            .kill_on_drop(true);
        command
    }

    pub fn tag(&self) -> &'static str {
        self.service.tag()
    }

    pub fn cleanup(&self) -> Command {
        let mut command = self.build_command("make");
        for key in [
            "HEYA_TARGET_GIB",
            "HEYA_PRODUCTION_TARGET_GIB",
            "HEYA_NSH_TARGET_GIB",
            "HEYA_COPIES_GIB",
            "HEYA_CACHE_AGE_MINUTES",
        ] {
            if let Some(value) = self.app_env.get(std::ffi::OsStr::new(key)) {
                command.env(key, value);
            }
        }
        command.args(["-s", "--no-print-directory", "cleanup-auto"]);
        command
    }

    /// A one-off command can read hundreds of gigabytes.
    pub fn optimized(&self) -> bool {
        self.service == Service::MetadataRun
    }

    pub fn cargo(&self, task: &str) -> Command {
        let mut cargo = self.build_command("cargo");
        cargo
            .args([task, "--locked", "--manifest-path"])
            .arg(self.manifest_root.join("Cargo.toml"));
        cargo
    }

    pub async fn binary(&self) -> Result<PathBuf> {
        #[derive(Deserialize)]
        struct CargoMetadata {
            target_directory: PathBuf,
        }
        let output = timeout(
            Duration::from_secs(30),
            self.cargo("metadata")
                .args(["--no-deps", "--format-version", "1"])
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: CargoMetadata = serde_json::from_slice(&output.stdout)?;
        Ok(metadata
            .target_directory
            .join(if self.optimized() { "release" } else { "debug" })
            .join(self.name))
    }

    /// Whether the workspace is a copy of commits, as `scripts/production` of the
    /// server makes it. No migration in it is still being written.
    pub fn committed(&self) -> bool {
        self.app_env
            .get(std::ffi::OsStr::new("HEYA_DEVELOPMENT_COMMITTED"))
            .is_some_and(|value| value == "true")
    }

    /// The number of the last migration in the workspace.
    pub fn last_migration(&self) -> Option<i64> {
        std::fs::read_dir(self.packages.first()?.join("migrations"))
            .ok()?
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".sql")?.split_once('_')?.0.parse().ok()
            })
            .max()
    }

    pub fn command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(&self.app_env)
            .current_dir(match self.service {
                Service::Heyarr => &self.manifest_root,
                _ => &self.root,
            })
            .kill_on_drop(true);
        command
    }

    pub fn application(&self, binary: &Path) -> Command {
        let mut command = self.command(binary);
        if self.service == Service::MetadataRun {
            command.args(&self.arguments);
        } else if self.service != Service::Heyarr {
            command.arg(if self.worker { "worker" } else { "serve" });
        }
        command
    }
}

fn home() -> Result<PathBuf> {
    env::home_dir().context("Could not find the home directory")
}

fn local_backend(config: &mut Environment) -> Result<()> {
    let Some(database) = config
        .get(std::ffi::OsStr::new("HEYA_DATABASE_URL"))
        .and_then(|value| value.to_str())
        .and_then(|value| Url::parse(value).ok())
    else {
        return Ok(());
    };
    if (database.host_str(), database.port(), database.path())
        != (Some("127.0.0.1"), Some(5470), "/heya")
    {
        return Ok(());
    }
    let origin = config
        .get(std::ffi::OsStr::new("HEYA_METADATA_URL"))
        .and_then(|value| value.to_str())
        .unwrap_or("http://127.0.0.1:3071");
    if config.contains_key(std::ffi::OsStr::new("HEYA_METADATA_TOKEN"))
        || origin.trim_end_matches('/') != "http://127.0.0.1:3071"
    {
        return Ok(());
    }
    let token = home()?.join(".config/heya/metadata-local.token");
    match fs::metadata(&token) {
        Ok(file) if file.is_file() => {
            ensure!(
                file.permissions().mode() & 0o077 == 0,
                "Set permissions on the local metadata token to 0600."
            );
            config.insert(
                "HEYA_METADATA_TOKEN".into(),
                fs::read_to_string(token)?.trim().into(),
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Where the shared service is. This belongs to the person who runs it, so it
/// is in a file of theirs and not here.
fn place(key: &str) -> Result<String> {
    let file = home()?.join(".config/heya-dev/metadata.env");
    let text = fs::read_to_string(&file).with_context(|| {
        format!(
            "{} is missing. It needs the lines KUBE_CONTEXT=... and DATABASE_HOST=...",
            file.display()
        )
    })?;
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .map(|value| value.trim().to_owned())
        .with_context(|| format!("{key} is missing in {}", file.display()))
}

async fn kube_fields(
    resource: &str,
    name: &str,
    fields: &[&str],
) -> Result<BTreeMap<String, Vec<u8>>> {
    let context = place("KUBE_CONTEXT")?;
    let kubeconfig = home()?
        .join(".kube/configs")
        .join(format!("{context}.yaml"));
    let section = if resource == "configmap" {
        "binaryData"
    } else {
        "data"
    };
    let mut template = String::from("go-template=");
    for key in fields {
        template.push_str(&format!("{{{{index .{section} \"{key}\"}}}}\n"));
    }
    let mut kubectl = Command::new("kubectl");
    // Away from home the cluster has another address. The files named here give
    // it, in the form of KUBECONFIG, which the option would override.
    match env::var_os("HEYA_KUBECONFIG") {
        Some(files) => kubectl.env("KUBECONFIG", files),
        None => kubectl.arg("--kubeconfig").arg(kubeconfig),
    };
    kubectl.kill_on_drop(true).args([
        "--context",
        context.as_str(),
        "--namespace",
        "heya",
        "get",
        resource,
        name,
        "-o",
        &template,
    ]);
    let output = timeout(Duration::from_secs(15), kubectl.output())
        .await
        .with_context(|| {
            format!(
                "No answer from Kubernetes within 15 s while reading {name}. \
                 Away from home, name the other address in HEYA_KUBECONFIG."
            )
        })??;
    ensure!(
        output.status.success(),
        "Could not read {name} from Kubernetes ({})",
        output.status
    );
    let mut result = BTreeMap::new();
    let mut lines = output.stdout.split(|byte| *byte == b'\n');
    for &field in fields {
        let value = STANDARD
            .decode(lines.next().unwrap_or_default())
            .with_context(|| format!("Invalid Kubernetes data for {name}/{field}"))?;
        ensure!(!value.is_empty(), "Missing {name}/{field}");
        result.insert(field.to_owned(), value);
    }
    Ok(result)
}

async fn secret(name: &str, field: &str) -> Result<String> {
    let mut fields = kube_fields("secret", name, &[field]).await?;
    String::from_utf8(fields.remove(field).context("Missing secret")?)
        .with_context(|| format!("Invalid UTF-8 for {name}/{field}"))
}

async fn worker_settings(config: &mut Environment) -> Result<()> {
    // Only the application inherits these values. Cargo and cleanup use build_env.
    let fields = [
        "HEYA_METADATA_ENABLED",
        "HEYA_METADATA_ANIDB_CLIENT",
        "HEYA_METADATA_DISCOGS_TOKEN",
        "HEYA_METADATA_FANART_KEY",
        "HEYA_METADATA_LASTFM_KEY",
        "HEYA_METADATA_METABRAINZ_TOKEN",
        "HEYA_METADATA_OMDB_KEY",
        "HEYA_METADATA_TIDAL_CLIENT_ID",
        "HEYA_METADATA_TIDAL_CLIENT_SECRET",
        "HEYA_METADATA_TMDB_TOKEN",
        "HEYA_METADATA_TVDB_API_KEY",
        "HEYA_METADATA_YOUTUBE_API_KEY",
    ];
    for (field, bytes) in kube_fields("secret", "heya-secrets", &fields).await? {
        let value =
            String::from_utf8(bytes).with_context(|| format!("Invalid UTF-8 for {field}"))?;
        config.insert(field.into(), value.into());
    }
    let mut keys = kube_fields("configmap", "musicbrainz-keyring", &["musicbrainz.gpg"]).await?;
    let directory = PathBuf::from(
        config
            .get(std::ffi::OsStr::new("HEYA_METADATA_DATA_DIR"))
            .context("Missing metadata data directory")?,
    );
    fs::create_dir_all(&directory)?;
    let keyring = directory.join("musicbrainz.gpg");
    let bytes = keys
        .remove("musicbrainz.gpg")
        .context("Missing MusicBrainz public keyring")?;
    fs::write(&keyring, bytes)?;
    config.insert(
        "HEYA_METADATA_MUSICBRAINZ_KEYRING".into(),
        keyring.into_os_string(),
    );
    config.insert(
        "HEYA_METADATA_REFRESH_PROVIDERS".into(),
        "anidb,anilist,apple,deezer,discogs,kitsu,musicbrainz,tidal,tmdb,tvdb,tvmaze,wikidata"
            .into(),
    );
    Ok(())
}

async fn live_metadata(config: &mut Environment, run_jobs: bool) -> Result<()> {
    const DATABASE: &str = "heya_catalog";
    const ONLY: &str = "HEYA_METADATA_ONLY";
    // With `ONLY=audiodb` the worker here takes these providers, and the one of
    // the released service keeps its queue and its schedule.
    let only = std::env::var(ONLY)
        .ok()
        .filter(|names| !names.trim().is_empty());
    ensure!(
        only.is_none() || !run_jobs,
        "ONLY and WORK=1 do not go together"
    );
    let host = place("DATABASE_HOST")?;
    let password = secret("heya-secrets", "APP_PASSWORD").await?;
    let pg = utf8_percent_encode(&password, NON_ALPHANUMERIC);
    config.retain(|key, _| {
        !key.to_string_lossy().starts_with("HEYA_METADATA_") || key == "HEYA_METADATA_DATA_DIR"
    });
    config.extend(
        [
            ("HEYA_METADATA_LISTEN", "127.0.0.1:3071".into()),
            (
                "HEYA_METADATA_DATABASE_URL",
                format!("postgres://heya:{pg}@{host}:5432/{DATABASE}"),
            ),
            ("HEYA_METADATA_CRON", run_jobs.to_string()),
            (
                "HEYA_METADATA_WORKER",
                (run_jobs || only.is_some()).to_string(),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into())),
    );
    if let Some(names) = only {
        println!("Serving metadata locally with shared storage, and asking only {names}.");
        // Keys that only this Mac has, until the service gets them too.
        for key in [
            "HEYA_METADATA_AUDIODB_KEY",
            "HEYA_METADATA_GENIUS_TOKEN",
            "HEYA_METADATA_SETLISTFM_KEY",
            "HEYA_METADATA_TICKETMASTER_KEY",
        ] {
            if let Ok(value) = place(key) {
                config.insert(key.into(), value.into());
            }
        }
        config.insert(ONLY.into(), names.into());
    } else if run_jobs {
        worker_settings(config).await?;
        println!("Running metadata API, workers and scheduler locally with shared storage.");
    } else {
        println!("Serving metadata locally with shared storage.");
    }
    Ok(())
}
