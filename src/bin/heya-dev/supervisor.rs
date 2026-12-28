use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use riverqueue::jiff::Timestamp;
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout};

use super::config::{Launch, Service};

type Snapshot = BTreeMap<PathBuf, (SystemTime, u64, u64)>;

fn remember(path: &Path, snapshot: &mut Snapshot) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(info) => {
            snapshot.insert(path.into(), (info.modified()?, info.len(), info.ino()));
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn sources(directory: &Path, kinds: &[&str], snapshot: &mut Snapshot) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            sources(&path, kinds, snapshot)?;
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| kinds.contains(&ext))
        {
            remember(&path, snapshot)?;
        }
    }
    Ok(())
}

fn snapshot(launch: &Launch) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::new();
    let mut kinds = vec!["rs", "sql", "html", "yaml", "yml"];
    // HeyArr has the files of its pages and its rules compiled in.
    if launch.service == Service::Heyarr {
        kinds.extend(["css", "js", "svg", "json"]);
    }
    for name in ["Cargo.toml", "Cargo.lock"] {
        remember(&launch.manifest_root.join(name), &mut snapshot)?;
    }
    for package in &launch.packages {
        for name in ["Cargo.toml", "build.rs"] {
            remember(&package.join(name), &mut snapshot)?;
        }
        // The viewing order files are compiled in.
        for name in ["src", "migrations", "viewing-orders", "trash"] {
            sources(&package.join(name), &kinds, &mut snapshot)?;
        }
    }
    Ok(snapshot)
}

pub struct ManagedChild {
    child: Child,
    group: libc::pid_t,
    reaped: bool,
}

impl ManagedChild {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let group = child.id().expect("new process has a PID") as libc::pid_t;
        Ok(Self {
            child,
            group,
            reaped: false,
        })
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // A negative PID addresses the process group created for this child.
        if unsafe { libc::kill(-self.group, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            // macOS answers this for a group whose processes have all exited
            // and wait to be reaped, as after a crash during a build.
            Some(libc::EPERM) if cfg!(target_os = "macos") => Ok(()),
            _ => Err(error),
        }
    }

    async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.reaped = true;
        Ok(status)
    }

    pub async fn stop(&mut self) -> io::Result<()> {
        if !self.reaped {
            self.signal(libc::SIGTERM)?;
            match timeout(Duration::from_secs(20), self.wait()).await {
                Ok(status) => {
                    status?;
                }
                Err(_) => {
                    self.signal(libc::SIGKILL)?;
                    self.wait().await?;
                }
            }
        }
        Ok(())
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped = status.is_some();
        Ok(status)
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.signal(libc::SIGKILL);
        }
    }
}

async fn ready(launch: &Launch, binary: &Path) -> bool {
    // HeyArr applies its migrations when it starts. One that is still being
    // written must not reach the database.
    if launch.service == Service::Heyarr {
        let mut git = launch.build_command("git");
        git.arg("-C")
            .arg(&launch.manifest_root)
            .args(["status", "--porcelain", "--", "migrations"])
            .stderr(Stdio::null());
        let status = timeout(Duration::from_secs(10), git.output()).await;
        return matches!(status, Ok(Ok(output)) if output.stdout.is_empty());
    }
    let mut command = launch.command(binary);
    command
        .args(["stats", "--json"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    matches!(timeout(Duration::from_secs(10), command.status()).await, Ok(Ok(status)) if status.success())
}

/// Bring the database of the service up to date.
async fn migrate(launch: &Launch, binary: &Path) -> Result<()> {
    println!(
        "[{}] Applying pending migrations of {}",
        launch.tag(),
        launch.name
    );
    let mut command = launch.command(binary);
    if launch.committed()
        && let Some(last) = launch.last_migration()
    {
        command.env("HEYA_DEVELOPMENT_MIGRATIONS", last.to_string());
    }
    let done = ManagedChild::spawn(command.arg("migrate"))
        .context("start migrations")?
        .wait()
        .await?;
    ensure!(done.success(), "migrations of {} failed", launch.name);
    Ok(())
}

async fn run_cleanup(launch: &Launch) {
    if !launch.auto_cleanup {
        return;
    }
    let result = launch.cleanup().status().await;
    if !matches!(result, Ok(status) if status.success()) {
        eprintln!(
            "[{}] Automatic build cache maintenance failed.",
            launch.tag()
        );
    }
}

pub async fn build(launch: &Launch) -> Result<bool> {
    build_with_running(launch, None).await
}

async fn build_with_running(launch: &Launch, previous_pid: Option<libc::pid_t>) -> Result<bool> {
    println!("[{}] Building {}", launch.tag(), launch.name);
    let mut cargo = launch.cargo("build");
    cargo.args(["-p", launch.name, "--bin", launch.name]);
    if launch.optimized() {
        cargo.arg("--release");
    }
    let built = ManagedChild::spawn(&mut cargo)
        .context("start cargo build")?
        .wait()
        .await?
        .success();
    if !built {
        if let Some(pid) = previous_pid {
            println!(
                "[{}] Build failed; keeping previous process (PID {pid}). Waiting for the next edit.",
                launch.tag()
            );
        } else {
            println!(
                "[{}] Build failed. Waiting for the next edit.",
                launch.tag()
            );
        }
    } else {
        run_cleanup(launch).await;
    }
    Ok(built)
}

/// Run one built file and start it again after it exits.
pub async fn keep(launch: &Launch, binary: &Path, app: &mut Option<ManagedChild>) -> Result<()> {
    loop {
        let child =
            ManagedChild::spawn(&mut launch.application(binary)).context("start service")?;
        println!(
            "[{}] {:.0} Started the fixed {} (PID {})",
            launch.tag(),
            Timestamp::now(),
            launch.name,
            child.group
        );
        let child = app.insert(child);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            sleep(Duration::from_millis(650)).await;
        };
        *app = None;
        println!(
            "[{}] {:.0} Server exited ({status}). Starting it again in 5 seconds.",
            launch.tag(),
            Timestamp::now()
        );
        sleep(Duration::from_secs(5)).await;
    }
}

async fn wait_until_quiet(launch: &Launch, mut current: Snapshot) -> io::Result<Snapshot> {
    let cap = Instant::now() + Duration::from_secs(10);
    loop {
        sleep(Duration::from_millis(350)).await;
        let next = snapshot(launch)?;
        if next == current || Instant::now() >= cap {
            return Ok(next);
        }
        current = next;
    }
}

pub async fn watch(launch: &Launch, binary: &Path, app: &mut Option<ManagedChild>) -> Result<()> {
    run_cleanup(launch).await;
    let mut seen = None;
    let mut readiness = None;
    // Only the start applies migrations. One that is still being written must
    // not reach the database with the next save. A copy of commits has none of
    // those, so there a later one is applied too when no server runs that it
    // could disturb.
    let mut fresh = true;
    loop {
        let current = snapshot(launch)?;
        if seen.as_ref() != Some(&current) {
            let settled = if seen.is_none() {
                current
            } else {
                wait_until_quiet(launch, current).await?
            };
            // Edits during compilation must trigger another build.
            seen = Some(settled);
            let previous_pid = app.as_ref().map(|child| child.group);
            readiness = build_with_running(launch, previous_pid)
                .await?
                .then_some((Instant::now(), true));
        }
        if let Some((check_at, first_check)) = readiness
            && Instant::now() >= check_at
        {
            let stopped = first_check && launch.committed() && app.is_none();
            if launch.migrates
                && (std::mem::take(&mut fresh) || stopped)
                && !ready(launch, binary).await
                && let Err(error) = migrate(launch, binary).await
            {
                println!("[{}] {error:#}", launch.tag());
            }
            if ready(launch, binary).await {
                readiness = None;
                if let Some(previous) = app {
                    previous.stop().await?;
                }
                let child = ManagedChild::spawn(&mut launch.application(binary))
                    .context("start service")?;
                println!(
                    "[{}] Started {} (PID {})",
                    launch.tag(),
                    launch.name,
                    child.group
                );
                *app = Some(child);
            } else {
                if first_check {
                    println!(
                        "[{}] The database is not ready for this build of {}. {} {}",
                        launch.tag(),
                        launch.name,
                        if app.is_some() {
                            "The previous one keeps running."
                        } else {
                            "No server runs."
                        },
                        if launch.service == Service::Heyarr {
                            "A migration is not committed yet."
                        } else if launch.migrates {
                            "Restart this command to apply new migrations."
                        } else {
                            "A release applies new migrations to the shared database."
                        }
                    );
                }
                readiness = Some((Instant::now() + Duration::from_secs(5), false));
            }
        }
        if let Some(child) = app
            && let Some(status) = child.try_wait()?
        {
            *app = None;
            if status.success() {
                println!(
                    "[{}] Server exited ({status}). Waiting for the next edit.",
                    launch.tag()
                );
            } else {
                println!(
                    "[{}] {:.0} Server exited ({status}). Starting it again in 10 seconds.",
                    launch.tag(),
                    Timestamp::now()
                );
                readiness = Some((Instant::now() + Duration::from_secs(10), false));
            }
        }
        sleep(Duration::from_millis(650)).await;
    }
}
