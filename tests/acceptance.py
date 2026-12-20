"""Black-box checks. All data lives in a disposable, loopback-only PostgreSQL."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
from urllib.parse import urlparse, parse_qs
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


def framework(server, sql, database):
    server.cli("stats", success=False)
    server.cli("migrate")
    server.cli("migrate")
    spec = json.loads(server.cli("openapi"))
    with server.run("serve") as url:
        for path in ("/health/live", "/health/ready", "/docs", "/docs/scalar.js"):
            assert http(url + path)[0]
        assert json.loads(http(url + "/openapi.json")[0]) == spec
        start = time.monotonic()
        stats = json.loads(http(url + "/stats")[0])
        cli_stats = json.loads(server.cli("stats", "--json"))
        # A UTC monthly budget counts down even on an empty database.
        elapsed = int(time.monotonic() - start) + 1
        for earlier, later in zip(stats.get("providers", []), cli_stats.get("providers", []), strict=True):
            if earlier.get("next_credit_seconds") is not None:
                assert 0 <= earlier.pop("next_credit_seconds") - later.pop("next_credit_seconds") <= elapsed
        assert stats == cli_stats
        server.cli("queue-ping")
        assert json.loads(server.cli("stats", "--json"))["queue"]["waiting"] == 1
        with server.run("worker"):
            eventually(lambda: sql("SELECT state FROM river_job WHERE kind='probe'", database) == "completed")
        sql("ALTER TABLE service_identity RENAME TO offline", database)
        http(url + "/health/live")
        http(url + "/health/ready", 503)
        sql("ALTER TABLE offline RENAME TO service_identity", database)
        http(url + "/health/ready")
    print(f"{database} · migrations, HTTP, OpenAPI, River and graceful shutdown passed")


@contextlib.contextmanager
def fixtures():
    calls = Counter()
    data = {}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            assert not self.headers.get("Authorization")
            parsed = urlparse(self.path)
            assert parsed.path.startswith("/3/movie/")
            movie = int(parsed.path.split("/")[-1])
            language = parse_qs(parsed.query)["language"][0]
            calls[movie, language] += 1
            status, fields = data.get(movie, (200, {}))
            if isinstance(fields, threading.Event):
                # Hold the reply while the caller terminates the worker.
                fields.wait(timeout=10)
                return
            response = json.dumps({"id": movie, "title": f"Fixture {movie}", **fields}).encode()
            self.send_response(status)
            if status == 429:
                self.send_header("Retry-After", "1")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", calls, data
        finally:
            server.shutdown()
            thread.join()


def metadata(service, sql, calls, data):
    def auth(name):
        return {"Authorization": "Bearer " + service.cli("client", "add", name).strip()}

    alice, bob = auth("alice"), auth("bob")
    with service.run("serve") as url:
        def movie(mid=42, code=200, method="GET", headers=alice, lang="en-US"):
            path = f"/v1/movies/tmdb/{mid}" + ("/ensure" if method == "POST" else "")
            return http(url + path + "?language=" + lang, code, method, headers)

        def ensure(mid=42, headers=alice, lang="en-US"):
            body, response = movie(mid, 202, "POST", headers, lang)
            receipt = json.loads(body)["request_id"]
            assert response["Location"] == f"/v1/requests/{receipt}"
            return url + response["Location"]

        def await_state(receipt, state):
            def done():
                progress = json.loads(http(receipt, headers=alice)[0])
                return progress if progress["state"] == state else None
            return eventually(done)

        def expire():
            sql("UPDATE source_record SET fresh_until=now()-interval '1 day' WHERE provider='tmdb' AND kind='movie' AND external='42'", "metadata")

        landing = http(url)[0]
        assert b"Browse the catalogue" in landing
        version = json.loads(http(url + "/openapi.json")[0])["info"]["version"]
        for asset in ("status.css", "catalogue.js", "graph.js"):
            assert f'"/{asset}?v={version}"'.encode() in landing
        assert b'data-stat="movies.cached"' in http(url+"/status")[0]
        assert b"text/css" in http(url + "/status.css")[1]["Content-Type"].encode()
        movie(code=401, headers={})
        movie(code=400, lang="xx")
        assert json.loads(movie("invalid", 400)[0])["code"] == "invalid_parameters"
        movie(0, 400)
        movie(code=404)
        assert not calls
        with ThreadPoolExecutor(max_workers=12) as executor:
            receipts = list(executor.map(lambda i: ensure(headers=alice if i % 2 == 0 else bob), range(48)))
        assert len(set(receipts[::2])) == len(set(receipts[1::2])) == 1
        assert receipts[0] != receipts[1]
        http(receipts[0], 404, headers=bob)
        assert sql("SELECT count(*) FROM river_job WHERE kind='fetch_source'", "metadata") == "1"
        assert not calls

        with service.run("worker"), service.run("worker"):
            assert await_state(receipts[0], "ready")["attempts"] == 1
            assert calls[42, "en-US"] == 1
            body, headers = movie()
            assert json.loads(body)["revision"] == 1
            assert headers["X-Heya-Freshness"] == "fresh"
            movie(code=304, headers={**alice, "If-None-Match": headers["ETag"]})
            with ThreadPoolExecutor(max_workers=12) as executor:
                assert all(executor.map(lambda _: movie(method="POST")[0] == body, range(100)))
            assert sql("SELECT count(*) FROM river_job WHERE kind='fetch_source'", "metadata") == "1"
            assert json.loads(service.cli("movie", "get", "42")) == json.loads(body)
            assert calls[42, "en-US"] == 1
            expire()
            assert movie()[1]["X-Heya-Freshness"] == "stale"
            assert calls[42, "en-US"] == 1
            assert await_state(ensure(), "ready")["revision"] == 1
            http(receipts[0], 404, headers=alice)
            expire()
            data[42] = (200, {"title": "Changed"})
            assert await_state(ensure(), "ready")["revision"] == 2
            assert await_state(ensure(lang="da-dk"), "ready")["revision"] == 1
            assert calls[42, "da-DK"] == 1
            expire()
            data[42] = (200, {"id": 25})
            assert await_state(ensure(), "failed")["error_code"] == "invalid_response"
            assert json.loads(movie()[0])["movie"]["title"] == "Changed"
            movie(code=409, method="POST")
            assert calls[42, "en-US"] == 4
            data[43] = (404, {})
            await_state(ensure(43), "missing")
            movie(43, 404, "POST")
            assert calls[43, "en-US"] == 1
            data[44] = (429, {})
            assert await_state(ensure(44), "failed")["attempts"] == 3
            movie(44, 409, "POST")
            assert calls[44, "en-US"] == 3
            data[45] = (401, {})
            assert await_state(ensure(45), "failed")["error_code"] == "credentials_rejected"
            movie(46, 503, "POST")
            service.cli("provider", "resume")
            assert await_state(ensure(46), "ready")["revision"] == 1
        with service.run("worker"):
            movie(44, 409, "POST")
            assert calls[44, "en-US"] == 3
            data[42] = (200, {"title": "Recovered"})
            service.cli("movie", "retry", "42")
            eventually(lambda: json.loads(movie()[0])["movie"]["title"] == "Recovered")
            assert json.loads(service.cli("movie", "explain", "42"))["revision"] == 3
        blocked = threading.Event()
        data[47] = (200, blocked)
        with service.run("worker", crash=True):
            receipt = ensure(47)
            eventually(lambda: calls[47, "en-US"] == 1)
        blocked.set()
        sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE provider='tmdb' AND kind='movie' AND external='47'", "metadata")
        with service.run("worker"):
            parked = await_state(receipt, "failed")
            assert parked["attempts"] == 1 and parked["error_code"] == "expired"
            movie(47, 409, "POST")
            assert calls[47, "en-US"] == 1
        # A full installation can still join work, and cannot crowd out its neighbour.
        with ThreadPoolExecutor(max_workers=10) as executor:
            batch = list(executor.map(ensure, range(1000, 1100)))
        assert ensure(1000) == batch[0]
        movie(1100, 429, "POST")
        ensure(1100, headers=bob)
        assert not calls[1100, "en-US"]
        service.cli("client", "revoke", "alice")
        movie(code=401)
        movie(headers=bob)
    print("Movies · deduplication, private receipts, ETags, revisions, rate limits, two workers, crash recovery and admission caps passed")


if __name__ == "__main__":
    with postgres() as (base, sql), fixtures() as (origin, calls, data):
        sql("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        framework(service, sql, "metadata")
        if BACKEND:
            sql("CREATE DATABASE backend")
            framework(Service("heya", base + "/backend"), sql, "backend")
            Service("heya-metadata", base + "/backend").cli("migrate", success=False)
            Service("heya", base + "/metadata").cli("stats", success=False)
        metadata(service, sql, calls, data)
