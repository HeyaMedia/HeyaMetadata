"""Reload a Rust service without interrupting the last successful build."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import time

ROOT = Path(__file__).resolve().parent


def inputs(workspace, packages):
    # CSS, JS, fonts and SVGs are loaded directly from disk in development.
    yield workspace / "Cargo.toml"
    yield workspace / "Cargo.lock"
    for base in packages:
        yield base / "Cargo.toml"
        yield base / "build.rs"
        for folder in ("src", "migrations"):
            for path in (base / folder).rglob("*"):
                if path.suffix in {".rs", ".sql", ".html"}:
                    yield path


def snapshot(workspace, packages):
    files = {}
    for path in inputs(workspace, packages):
        try:
            info = path.stat()
        except FileNotFoundError:
            continue
        files[path] = (info.st_mtime_ns, info.st_size, info.st_ino)
    return files


def stop(child):
    if child is None or child.poll() is not None:
        return
    child.terminate()
    try:
        child.wait(timeout=20)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait()


def ready(binary, env):
    # Both services check SQLx and River before reading stats. Keep the
    # running process until the replacement can use the database.
    try:
        result = subprocess.run([binary, "stats", "--json"], env=env, timeout=10,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        return result.returncode == 0
    except subprocess.TimeoutExpired:
        return False


def run(worker, *, workspace=ROOT, packages=None, name="heya-metadata"):
    if packages is None:
        packages = [ROOT, ROOT / "crates/api"]
    manifest = ["--manifest-path", str(workspace / "Cargo.toml")]
    env = os.environ.copy()
    # Application configuration belongs to the running service. Cargo can
    # execute third-party build scripts and does not need provider credentials.
    build_env = {k: v for k, v in env.items() if not k.startswith(("HEYA_", "INFISICAL_"))}
    info = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps", *manifest],
        env=build_env,
    )
    target = Path(json.loads(info)["target_directory"])
    command = [target / "debug" / name, "worker" if worker else "serve"]
    if name == "heya-metadata" and not worker:
        env["HEYA_METADATA_DEV_ASSETS"] = "1"
        command.append("--local-catalog")
    child = None
    seen = None
    check_at = None
    try:
        while True:
            current = snapshot(workspace, packages)
            if current != seen:
                # Coalesce formatter writes. Remember this exact snapshot so
                # edits made during compilation will trigger another build.
                time.sleep(0.35)
                seen = snapshot(workspace, packages)
                print(f"[dev] Building {name}", flush=True)
                build = subprocess.run(["cargo", "build", "--locked", *manifest, "-p", name, "--bin", name], env=build_env)
                check_at = 0 if build.returncode == 0 else None
                if build.returncode:
                    print("[dev] Build failed. Waiting for the next edit.", flush=True)
            if check_at is not None and time.monotonic() >= check_at:
                if ready(command[0], env):
                    check_at = None
                    stop(child)
                    child = subprocess.Popen(command, env=env)
                    print(f"[dev] Started {name} (PID {child.pid})", flush=True)
                else:
                    if check_at == 0:
                        print(f"[dev] Waiting for {name} database readiness. Check PostgreSQL and pending migrations.", flush=True)
                    check_at = time.monotonic() + 5
            if child is not None and child.poll() is not None:
                print(f"[dev] Server exited ({child.returncode}). Waiting for the next edit.", flush=True)
                child = None
            time.sleep(0.65)
    finally:
        stop(child)


def terminate(*_):
    raise KeyboardInterrupt


def main(**options):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", action="store_true", help="Run the independent queue worker")
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, terminate)
    try:
        run(args.worker, **options)
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    os.chdir(ROOT)
    main()
