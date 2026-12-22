"""Shared helpers for Python checks that use disposable service instances."""
import contextlib
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile
import time
from urllib import error, request

ROOT = Path(__file__).resolve().parents[1]
# Ask Cargo so test binaries follow both CARGO_TARGET_DIR and .cargo/config.toml.
BIN = Path(json.loads(sp.check_output(
    ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
    cwd=ROOT, text=True,
))["target_directory"]) / "debug"
# The parent integration suite explicitly supplies the Heya media server.
BACKEND = os.environ.get("HEYA_TEST_BACKEND")
if BACKEND and not Path(BACKEND).is_file():
    raise FileNotFoundError(BACKEND)


def eventually(check):
    for _ in range(150):
        if result := check():
            return result
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {check}")


def http(url, code=200, method="GET", headers=None):
    req = request.Request(url, method=method, headers=headers or {})
    try:
        res = request.urlopen(req, timeout=5)
    except error.HTTPError as e:
        res = e
    with res:
        body = res.read()
        assert res.status == code, (req.full_url, res.status, body[:300])
        assert res.headers.get("x-request-id")
        return body, res.headers


@contextlib.contextmanager
def postgres(*, storage="256m"):
    password = secrets.token_hex(16)
    container = sp.check_output([
        "docker", "run", "--rm", "-d", "--tmpfs", f"/var/lib/postgresql:rw,size={storage}",
        "-p", "127.0.0.1::5432", "-e", "POSTGRES_PASSWORD", "postgres:18-alpine",
    ], env=dict(os.environ, POSTGRES_PASSWORD=password), text=True).strip()
    try:
        def sql(statement, database="postgres"):
            return sp.check_output([
                "docker", "exec", container, "psql", "-U", "postgres", "-d", database,
                "-XAt", "-v", "ON_ERROR_STOP=1", "-c", statement,
            ], text=True).strip()

        eventually(lambda: sp.run(["docker", "exec", container, "pg_isready", "-qh",
                                   "127.0.0.1", "-U", "postgres"]).returncode == 0)
        port = sp.check_output(["docker", "port", container, "5432/tcp"], text=True).strip().split(":")[-1]
        def restore(source, target):
            sql("CREATE DATABASE " + target)
            dump = sp.check_output(["docker", "exec", container, "pg_dump", "-U", "postgres", source])
            sp.run(["docker", "exec", "-i", container, "psql", "-Xq", "-v", "ON_ERROR_STOP=1",
                    "-U", "postgres", "-d", target], input=dump, check=True, stdout=sp.DEVNULL)
        sql.restore = restore
        yield f"postgres://postgres:{password}@127.0.0.1:{port}", sql
    finally:
        sp.run(["docker", "stop", "-t", "2", container], check=True, stdout=sp.DEVNULL)


class Service:
    def __init__(self, binary, url, **settings):
        self.binary = BACKEND if binary == "heya" else str(BIN / binary)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("HEYA_")}
        self.env.update(RUST_LOG="info", **settings)
        self.env[binary.upper().replace("-", "_") + "_DATABASE_URL"] = url

    def environment(self, tmp):
        # Parallel test runs must never share or lock the live data directories.
        # A provider fixture keeps previews only in a directory its test names.
        env = {"HEYA_DATA_DIR": tmp, **self.env}
        if "HEYA_METADATA_FIXTURE_ORIGIN" not in env:
            env.setdefault("HEYA_METADATA_DATA_DIR", tmp)
        return env

    def cli(self, *args, success=True, timeout=15):
        with tempfile.TemporaryDirectory() as tmp:
            result = sp.run([self.binary, *args], env=self.environment(tmp), text=True, capture_output=True,
                            timeout=timeout)
        assert (result.returncode == 0) == success, (args, result.stderr)
        return result.stdout

    @contextlib.contextmanager
    def run(self, role, *, crash=False):
        args = ["serve", "--listen", "127.0.0.1:0"] if role == "serve" else [role]
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "service.log"
            with log.open("w") as stream:
                proc = sp.Popen([self.binary, "--log-json", *args], env=self.environment(tmp), stderr=stream)
            try:
                def started():
                    assert proc.poll() is None, log.read_text()
                    for line in log.read_text().splitlines():
                        if not line.endswith("}"):
                            continue
                        fields = json.loads(line)["fields"]
                        if "address" in fields:
                            return "http://" + fields["address"]
                        if (role == "worker" and fields.get("message") == "worker started") or (role == "cron" and fields.get("message") == "scheduler started"):
                            return True
                yield eventually(started)
            finally:
                if crash:
                    proc.kill()
                else:
                    proc.terminate()
                try:
                    assert proc.wait(20) == (-9 if crash else 0), log.read_text()
                    assert "could not dispatch deferred sources" not in log.read_text(), log.read_text()
                except sp.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
