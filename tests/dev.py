"""Verify the development supervisor with a temporary, dependency-free Rust project."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def wait_until(check, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise AssertionError("timed out waiting for development server")


def run(directory, service, package, worker=False, wrapper=None):
    base = directory / service if wrapper else directory
    source = base / "src" / "main.rs"
    source.parent.mkdir(parents=True)
    (base / "Cargo.toml").write_text(f'[package]\nname = "{package}"\nversion = "0.1.0"\nedition = "2024"\n')
    if wrapper:
        (directory / "metadata").mkdir(exist_ok=True)
        shutil.copyfile(wrapper, directory / "dev.py")
        shutil.copyfile(ROOT / "dev.py", directory / "metadata/dev.py")
        if service == "backend":
            (directory / "Cargo.toml").write_text('[workspace]\nmembers = ["backend"]\nresolver = "3"\n')
    else:
        shutil.copyfile(ROOT / "dev.py", directory / "dev.py")
    marker = directory / "started"
    log = directory / "build.log"
    code = """
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.join(" ") == "stats --json" {
        std::process::exit(i32::from(std::path::Path::new("migration-pending").exists()));
    }
    assert_eq!(args.join(" "), std::env::var("HEYA_TEST_ARGS").unwrap());
    assert!(option_env!("HEYA_TEST_ARGS").is_none());
    assert!(option_env!("INFISICAL_TEST_PROBE").is_none());
    std::fs::write("started", std::process::id().to_string()).unwrap();
    loop { std::thread::park(); }
}
"""
    source.write_text(code)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO_TARGET_", "HEYA_"))}
    env["CARGO_NET_OFFLINE"] = "true"
    env["CARGO_TARGET_DIR"] = str(directory / "target")
    env["INFISICAL_TEST_PROBE"] = "fixture"
    env["HEYA_TEST_ARGS"] = "worker" if worker else ("serve --local-catalog" if service == "metadata" else "serve")
    subprocess.run(["cargo", "generate-lockfile"], cwd=base, env=env, check=True)

    def pid():
        value = marker.read_text() if marker.exists() else ""
        return int(value) if value else None

    with log.open("w") as out:
        command = [sys.executable, "dev.py"] + ([service] if wrapper else []) + (["--worker"] if worker else [])
        app = subprocess.Popen(command, cwd=directory, env=env,
                               stdout=out, stderr=subprocess.STDOUT)
        try:
            first = wait_until(pid)
            (source.parent / "status.css").write_text("body {}")
            (directory / "target" / "ignored.rs").write_text("ignored")
            time.sleep(1.6)
            assert pid() == first and log.read_text().count("[dev] Building") == 1
            source.write_text("invalid Rust")
            wait_until(lambda: "[dev] Build failed" in log.read_text())
            os.kill(first, 0)
            assert pid() == first
            source.write_text(code + "// formatting pass\n")
            source.write_text(code + "// saved\n")
            wait_until(lambda: pid() not in (first, None))
            time.sleep(1.6)
            assert log.read_text().count("[dev] Building") == 3
            last = pid()
            os.kill(last, 0)
            if service == "metadata" and not worker:
                pending = directory / "migration-pending"
                pending.touch()
                (base / "migrations").mkdir()
                (base / "migrations" / "0002_example.sql").write_text("SELECT 1;")
                wait_until(lambda: "database readiness" in log.read_text())
                assert pid() == last
                os.kill(last, 0)
                pending.unlink()
                wait_until(lambda: pid() not in (last, None))
                assert log.read_text().count("[dev] Building") == 4
                last = pid()
            shared = (directory / "metadata" if wrapper else directory) / "crates/api/src"
            shared.mkdir(parents=True)
            (shared / "lib.rs").write_text("// changed wire types")
            wait_until(lambda: pid() not in (last, None))
            last = pid()
        except Exception:
            print(log.read_text())
            raise
        finally:
            app.terminate()
            app.wait(timeout=15)
    for child in (first, last):
        try:
            os.kill(child, 0)
        except ProcessLookupError:
            continue
        raise AssertionError("server process survived a reload or shutdown")
    print(f"{service} {env['HEYA_TEST_ARGS']} · build environment isolated, assets ignored, failed build kept serving, edits coalesced, shutdown clean")


if __name__ == "__main__":
    for worker in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), "metadata", "heya-metadata", worker)
