"""Shared HTTP fixtures used by the remaining Python metadata checks."""

import contextlib
import json
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib import error, request
from urllib.parse import parse_qs, urlparse

from acceptance import Service, eventually, postgres


def mbid(n):
    return f"00000000-0000-4000-8000-{n:012}"


class Stub:
    def __init__(self):
        self.calls = Counter()
        self.routes = {}

    @contextlib.contextmanager
    def serve(self):
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(handler):
                assert handler.path == "/v2/lookup"
                assert not any(key in handler.headers for key in ["Acoustid-App-Key", "Acoustid-User-Key"])
                handler.params = parse_qs(handler.rfile.read(int(handler.headers["Content-Length"])).decode())
                handler.do_GET()

            def do_GET(handler):
                assert "Authorization" not in handler.headers
                path = urlparse(handler.path)
                query = getattr(handler, "params", parse_qs(path.query))
                assert "apikey" not in query
                self.calls[path.path] += 1
                value = self.routes.get(path.path, (404, {}))
                if callable(value):
                    value = value(query)
                status, body, *extra = value if isinstance(value, tuple) else (200, value)
                payload = body if isinstance(body, bytes) else json.dumps(body).encode()
                handler.send_response(status)
                for headers in extra:
                    for name, val in headers.items():
                        handler.send_header(name, val)
                handler.send_header("Content-Length", str(len(payload)))
                handler.end_headers()
                try:
                    handler.wfile.write(payload)
                except (ConnectionResetError, BrokenPipeError):
                    pass

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}"
            finally:
                server.shutdown()
                thread.join()


class Api:
    def __init__(self, base, token):
        self.base = base
        self.token = token

    def send(self, path, data=None, code=200, headers=None):
        req = request.Request(
            self.base + path,
            data=None if data is None else json.dumps(data).encode(),
            headers={
                "Authorization": "Bearer " + self.token,
                "Content-Type": "application/json",
                **(headers or {}),
            },
        )
        try:
            response = request.urlopen(req, timeout=12)
        except error.HTTPError as ex:
            response = ex
        with response as r:
            raw = r.read()
            assert r.status == code, (path, r.status, raw[:200])
            return (json.loads(raw) if raw else None), r.headers

    def get(self, path, **options):
        return self.send(path, **options)[0]

    def post(self, path, data=None, code=200):
        return self.send(path, {} if data is None else data, code)[0]

    def wait(self, decision, state="ready"):
        assert decision["state"] == "pending", decision
        url = "/v1/requests/" + decision["request_id"]

        def complete():
            row = self.get(url)
            if row["state"] in ("running", "queued"):
                return None
            assert row["state"] == state, row
            return row

        return eventually(complete)

    def fetch(self, kind, ids, language="en-US"):
        req = {"kind": kind, "ids": ids, "language": language}
        outcome = self.post("/v1/discoveries", req, 202)
        self.wait(outcome)
        match = self.post("/v1/discoveries", req)
        assert match["state"] == "resolved", match
        return match["entity_id"]
