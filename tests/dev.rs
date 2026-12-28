#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const APP: &str = r#"
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["migrate"] {
        std::fs::remove_file("migration-pending").unwrap();
        return;
    }
    if args.join(" ") == "stats --json" {
        std::process::exit(i32::from(std::path::Path::new("migration-pending").exists()));
    }
    let settings = std::env::var("HEYA_TEST_SETTINGS").unwrap_or_default();
    let mode = std::env::var("TEST_MODE").unwrap();
    let role = std::env::var("TEST_ROLE").unwrap();
    let root = std::env::current_dir().unwrap();
    assert_eq!(args, [role.clone()]);
    assert!(option_env!("HEYA_TEST_SETTINGS").is_none());
    assert!(option_env!("INFISICAL_TEST_PROBE").is_none());
    let metadata_data = if mode == "standalone" { ".data" } else { ".data/metadata" };
    assert_eq!(std::path::PathBuf::from(std::env::var_os("HEYA_DATA_DIR").unwrap()), root.join(".data"));
    assert_eq!(std::path::PathBuf::from(std::env::var_os("HEYA_METADATA_DATA_DIR").unwrap()), root.join(metadata_data));
    assert_eq!(settings, "fixture");
    if matches!(&*mode, "live" | "once" | "work") {
        let jobs = mode == "work";
        assert_eq!(std::env::var("HEYA_METADATA_CRON").unwrap(), jobs.to_string());
        assert_eq!(std::env::var("HEYA_METADATA_WORKER").unwrap(), jobs.to_string());
        assert_eq!(std::env::var_os("HEYA_METADATA_TMDB_TOKEN").is_some(), jobs);
        assert!(option_env!("HEYA_METADATA_TMDB_TOKEN").is_none());
        if jobs {
            let keyring = std::env::var_os("HEYA_METADATA_MUSICBRAINZ_KEYRING").unwrap();
            assert_eq!(std::fs::read(keyring).unwrap(), b"fixture");
        }
        assert!(std::env::var("HEYA_METADATA_DATABASE_URL").unwrap().contains("fixture%40pg@database.example:"));
        assert!(std::env::var("HEYA_METADATA_TEST_OVERRIDE").is_err());
    } else {
        assert_eq!(std::env::var("HEYA_METADATA_DATABASE_URL").unwrap(), "fixture-database");
    }
    assert_eq!(std::env::var("HEYA_METADATA_DEV_ASSETS").as_deref().ok(),
        (role == "serve" && matches!(&*mode, "standalone" | "live" | "work")).then_some("1"));
    std::fs::write("started", std::process::id().to_string()).unwrap();
    if mode != "once" {
        loop { std::thread::park(); }
    }
}
"#;

struct Launcher {
    child: Child,
    marker: PathBuf,
    log: PathBuf,
}

impl Launcher {
    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn pid(&self) -> Option<i32> {
        fs::read_to_string(&self.marker).ok()?.parse().ok()
    }

    fn wait<T>(&self, label: &str, check: impl Fn() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(value) = check() {
                return value;
            }
            sleep(Duration::from_millis(100));
        }
        panic!("Timed out waiting for {label}\n{}", self.log());
    }

    fn builds(&self, tag: &str) -> usize {
        self.log().matches(&format!("[{tag}] Building")).count()
    }

    fn stop(&mut self) {
        let pid = self.child.id() as i32;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}\n{}", self.log());
                return;
            }
            sleep(Duration::from_millis(100));
        }
        panic!("Launcher did not stop\n{}", self.log());
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let pid = self.child.id() as i32;
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(22);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                sleep(Duration::from_millis(100));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn alive(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
}

fn write_stub(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let kubectl = bin.join("kubectl");
    fs::write(
        &kubectl,
        r#"#!/bin/sh
printf '%s' "$*" | while IFS= read -r field; do
  case "$field" in
    *APP_PASSWORD*) echo Zml4dHVyZUBwZw== ;;
    *index*) echo Zml4dHVyZQ== ;;
  esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(kubectl, fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

fn exercise(service: &str, mode: &str, worker: bool) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let combined = mode != "standalone";
    let base = if combined {
        root.join(service)
    } else {
        root.clone()
    };
    let package = if service == "backend" {
        "heya"
    } else {
        "heya-metadata"
    };
    let source = base.join("src/main.rs");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, APP).unwrap();
    fs::write(
        base.join("Cargo.toml"),
        format!("[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
    )
    .unwrap();
    let manifest_root = if service == "backend" {
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"backend\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        &root
    } else {
        &base
    };
    let cargo = env!("CARGO");
    assert!(
        Command::new(cargo)
            .arg("generate-lockfile")
            .arg("--offline")
            .current_dir(manifest_root)
            .status()
            .unwrap()
            .success()
    );

    let bin = write_stub(&root);
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let target = root.join("target");
    let log = root.join("launcher.log");
    let output = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_heya-dev"));
    command.env_clear();
    for key in ["RUSTUP_TOOLCHAIN", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    // A home of its own names the shared service. The tools stay in the real one.
    let real = std::env::home_dir().unwrap();
    for (key, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        command.env(
            key,
            std::env::var_os(key).unwrap_or_else(|| real.join(folder).into()),
        );
    }
    let home = root.join("home");
    fs::create_dir_all(home.join(".config/heya-dev")).unwrap();
    fs::write(
        home.join(".config/heya-dev/metadata.env"),
        "KUBE_CONTEXT=fixture\nDATABASE_HOST=database.example\n",
    )
    .unwrap();
    command
        .env("HOME", home)
        .env("PATH", path)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_NET_OFFLINE", "true")
        .env("TEST_MODE", mode)
        .env("TEST_ROLE", if worker { "worker" } else { "serve" })
        .env("HEYA_TEST_SETTINGS", "fixture")
        .env("INFISICAL_TEST_PROBE", "fixture")
        .env("HEYA_METADATA_DATABASE_URL", "fixture-database")
        .env("HEYA_METADATA_TEST_OVERRIDE", "fixture")
        .current_dir(&root)
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .stdin(Stdio::null());
    if combined {
        command
            .arg("--workspace")
            .arg(&root)
            .arg(if mode == "once" {
                "metadata-once"
            } else {
                service
            });
    }
    if worker {
        command.arg("--worker");
    }
    if mode == "work" {
        command.arg("--work");
    }
    // Only who may work the shared database brings it up to date at the start.
    let pending = root.join("migration-pending");
    if matches!(mode, "live" | "work") {
        fs::write(&pending, "").unwrap();
    }
    let mut launcher = Launcher {
        child: command.spawn().unwrap(),
        marker: root.join("started"),
        log,
    };
    if mode == "live" {
        launcher.wait("the note about a release", || {
            launcher
                .log()
                .contains("A release applies new migrations")
                .then_some(())
        });
        assert!(pending.exists() && launcher.pid().is_none());
        fs::remove_file(&pending).unwrap();
    }
    let first = launcher.wait("first launch", || launcher.pid());
    assert!(!pending.exists());
    if mode == "once" {
        assert!(
            launcher.child.wait().unwrap().success(),
            "{}",
            launcher.log()
        );
        assert_eq!(launcher.builds(service), 1);
        return;
    }

    fs::write(source.with_file_name("status.css"), "body {}").unwrap();
    fs::write(target.join("ignored.rs"), "ignored").unwrap();
    sleep(Duration::from_millis(1600));
    assert_eq!(launcher.pid(), Some(first));
    assert_eq!(launcher.builds(service), 1);

    fs::write(&source, "invalid Rust").unwrap();
    launcher.wait("failed build", || {
        launcher
            .log()
            .contains(&format!(
                "[{service}] Build failed; keeping previous process"
            ))
            .then_some(())
    });
    assert_eq!(launcher.pid(), Some(first));
    assert!(alive(first));
    fs::write(&source, format!("{APP}\n// First save\n")).unwrap();
    fs::write(&source, format!("{APP}\n// Second save\n")).unwrap();
    let mut last = launcher.wait("successful reload", || {
        launcher.pid().filter(|pid| *pid != first)
    });
    sleep(Duration::from_millis(1600));
    assert_eq!(launcher.builds(service), 3);
    assert!(!alive(first));
    assert!(alive(last));

    if service == "metadata" && !worker {
        fs::write(&pending, "").unwrap();
        fs::create_dir(base.join("migrations")).unwrap();
        fs::write(base.join("migrations/0002_example.sql"), "SELECT 1;").unwrap();
        launcher.wait("pending migration", || {
            launcher
                .log()
                .contains("database is not ready")
                .then_some(())
        });
        assert_eq!(launcher.pid(), Some(last));
        assert!(alive(last));
        fs::remove_file(pending).unwrap();
        last = launcher.wait("database ready", || {
            launcher.pid().filter(|pid| *pid != last)
        });
        assert_eq!(launcher.builds(service), 4);
    }

    let shared = if service == "backend" {
        "vendor/metadata/api/src"
    } else {
        "crates/api/src"
    };
    fs::create_dir_all(base.join(shared)).unwrap();
    fs::write(base.join(shared).join("lib.rs"), "// Wire types changed").unwrap();
    let latest = launcher.wait("dependency reload", || {
        launcher.pid().filter(|pid| *pid != last)
    });
    assert!(!alive(last));
    launcher.stop();
    assert!(!alive(latest));
}

#[test]
fn standalone_http() {
    exercise("metadata", "standalone", false);
}
#[test]
fn standalone_worker() {
    exercise("metadata", "standalone", true);
}
#[test]
fn workspace_backend_http() {
    exercise("backend", "workspace", false);
}
#[test]
fn workspace_backend_worker() {
    exercise("backend", "workspace", true);
}
#[test]
fn workspace_metadata_http() {
    exercise("metadata", "live", false);
}
#[test]
fn workspace_metadata_that_works() {
    exercise("metadata", "work", false);
}
#[test]
fn workspace_metadata_worker() {
    exercise("metadata", "workspace", true);
}
#[test]
fn workspace_metadata_once() {
    exercise("metadata", "once", false);
}

/// HeyArr reads neither the settings of the others nor their arguments, and its
/// pages are compiled in.
#[test]
fn workspace_heyarr() {
    const HEYARR: &str = r#"
fn main() {
    assert_eq!(std::env::args().count(), 1);
    assert!(option_env!("HEYARR_PORT").is_none());
    assert_eq!(std::env::var("HEYARR_PORT").unwrap(), "3080");
    let _page = include_str!("page.js");
    std::fs::write("started", std::process::id().to_string()).unwrap();
    loop { std::thread::park(); }
}
"#;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let base = root.join("heyarr");
    for folder in ["src", "migrations"] {
        fs::create_dir_all(base.join(folder)).unwrap();
    }
    fs::write(base.join("src/main.rs"), HEYARR).unwrap();
    fs::write(base.join("src/page.js"), "// One").unwrap();
    let manifest = "[package]\nname = \"heyarr\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    fs::write(base.join("Cargo.toml"), manifest).unwrap();
    let run = |program: &str, args: &[&str]| {
        let status = Command::new(program).args(args).current_dir(&base).status();
        assert!(status.unwrap().success());
    };
    run(env!("CARGO"), &["generate-lockfile", "--offline"]);
    run("git", &["init", "-q"]);
    let log = root.join("launcher.log");
    let output = File::create(&log).unwrap();
    let mut launcher = Launcher {
        child: Command::new(env!("CARGO_BIN_EXE_heya-dev"))
            .arg("--workspace")
            .arg(&root)
            .arg("heyarr")
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("HEYARR_PORT", "3080")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
        marker: base.join("started"),
        log,
    };
    let first = launcher.wait("first launch", || launcher.pid());
    fs::write(base.join("src/page.js"), "// Two").unwrap();
    let second = launcher.wait("a changed page", || {
        launcher.pid().filter(|pid| *pid != first)
    });
    // A migration that nobody has committed stays away from the database.
    let migration = base.join("migrations/0001_example.sql");
    fs::write(&migration, "SELECT 1;").unwrap();
    launcher.wait("the note about the migration", || {
        let log = launcher.log();
        log.contains("is not committed yet").then_some(())
    });
    assert_eq!(launcher.pid(), Some(second));
    assert!(alive(second));
    launcher.stop();
    assert!(!alive(second));
}
