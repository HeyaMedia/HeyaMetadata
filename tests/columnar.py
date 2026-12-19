"""Exercise hybrid storage and recovery with disposable ClickHouse and PostgreSQL."""
import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import re
import secrets
import subprocess as sp
import tarfile
import tempfile
import threading
from urllib import request, error, parse
from acceptance import http
from catalog import Api, Service, Stub, eventually, postgres
from musicbrainz import archive, manifest, paging, run as mirror, uid


def large_release(folder, edition):
    # A complete box set can exceed both the original 64 MiB decoder
    # limit and the generic 128 MiB HTTP response limit. Keep the fixture
    # ephemeral, with ordinary records on either side of the outlier.
    padding = b"x" * (1 << 20)
    prefix = ('{"id":"' + uid(901) + '","title":"Box set","notes":"').encode()
    suffix = b'","media":[]}'
    digest = hashlib.sha256()
    with tempfile.TemporaryFile() as rows:
        rows.write(json.dumps(edition).encode() + b"\n")
        for part in [prefix, *([padding] * 129), suffix]:
            rows.write(part)
            digest.update(part)
        rows.write(b"\n" + json.dumps(dict(id=uid(902), title="After")).encode())
        with tarfile.open(folder / "release.tar.xz", "w:xz", preset=0) as tar:
            for name, stream in [("SCHEMA_SEQUENCE", io.BytesIO(b"31")),
                                 ("REPLICATION_SEQUENCE", io.BytesIO(b"42")),
                                 ("mbdump/release", rows),
                                 ("JSON_DUMPS_SCHEMA_NUMBER", io.BytesIO(b"1"))]:
                header = tarfile.TarInfo(name)
                header.size = stream.seek(0, os.SEEK_END)
                stream.seek(0)
                tar.addfile(header, stream)
    return digest.hexdigest()


@contextlib.contextmanager
def lost_insert_responses(service):
    """Lose one request and one acknowledgement in a disposable snapshot."""
    origin = service.env["HEYA_METADATA_CLICKHOUSE_URL"]
    assert origin.startswith("http://127.0.0.1:")
    attempts = []
    receipts = []

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            sql = parse.parse_qs(parse.urlsplit(self.path).query).get("query", [""])[0]
            inserting = "heya-chunk-" in sql
            if inserting:
                attempts.append(sql)
                if len(attempts) == 1:
                    return  # Failed before reaching ClickHouse.
            if b"uniqExact(mbid) FROM heya_musicbrainz" in body and b"mbid IN" in body:
                receipts.append(body)
            headers = {k:v for k,v in self.headers.items() if k.lower().startswith("x-clickhouse-")}
            req = request.Request(origin + self.path, body, headers=headers)
            try:
                response = request.urlopen(req, timeout=30)
            except error.HTTPError as exc:
                response = exc
            with response:
                result = response.read()
                if inserting and len(attempts) == 2 and response.status == 200:
                    return  # ClickHouse committed. The client never saw the reply.
                self.send_response(response.status)
                self.send_header("Content-Length", str(len(result)))
                self.end_headers()
                self.wfile.write(result)

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = f"http://127.0.0.1:{server.server_port}"
        try:
            yield
        finally:
            service.env["HEYA_METADATA_CLICKHOUSE_URL"] = origin
            server.shutdown()
            thread.join()
    assert len(receipts) == 2 and attempts[0] == attempts[1] and attempts[1] != attempts[2]
    print("ClickHouse · retried a lost insert and verified a lost acknowledgement without duplication")


def progressive(base, sql, settings, query, work, verification):
    sql("CREATE DATABASE direct")
    query("CREATE DATABASE direct")
    service = Service("heya-metadata", base + "/direct", **settings,
                      HEYA_METADATA_CLICKHOUSE_DATABASE="direct",
                      HEYA_METADATA_CATALOG_STORAGE="clickhouse")
    service.env.update({k: verification[k] for k in ("PATH", "HEYA_METADATA_MUSICBRAINZ_KEYRING")})
    cli = service.cli
    cli("migrate")
    cli("archive", "enable")
    folder = Path(work) / "baseline"
    artist = {"id": uid(2), "name": "Test artist"}
    group = {"id": uid(9), "title": "Early album", "primary-type": "Other", "artist-credit": [{"artist": artist}]}
    edition = {"id": uid(8), "title": "Released", "release-group": group, "artist-credit": group["artist-credit"],
               "media": [{"position": 1, "tracks": [{"id": uid(89), "position": 1, "number": "1",
                   "title": "Late track", "recording": {"id": uid(90), "title": "Late track", "length": 187000}}]}]}
    kinds = "area,artist,event,instrument,label,place,recording,release,release-group,series,work"
    for i, kind in enumerate(kinds.split(",")):
        row = {"artist": artist, "release-group": group, "release": edition}.get(kind, dict(id=uid(i + 1), name=kind))
        archive(folder, kind, 42, [row], schema=2 if kind == "release" else 1)
    manifest(folder)
    args = ("musicbrainz", "snapshot", "--progressive", "--directory", str(folder), "--types", "all")
    with lost_insert_responses(service):
        cli(*args, success=False, timeout=90)
    status = json.loads(cli("musicbrainz", "status"))
    assert set(status["checkpoint"]["kinds"]) == set(kinds.split(",")) - {"release"}, status
    assert json.loads(cli("musicbrainz", "get", "artist", uid(2))) == artist
    cli("musicbrainz", "get", "release", uid(8), success=False)
    assert sql("SELECT count(*) FROM projection", "direct") == "0"
    # A visitor can open a group hours before the release archive commits.
    # Revisit the same URL without expiring the group or restarting the API.
    stub = Stub()
    with stub.serve() as origin:
        service.env.update(HEYA_METADATA_FIXTURE_ORIGIN=origin, HEYA_METADATA_MUSICBRAINZ_READ="true")
        with service.run("serve") as url:
            album = url + "/catalog/" + group["id"]
            visitor = {"Host": "heya.media", "X-Forwarded-For": "203.0.113.8", "User-Agent": "Mozilla/5.0"}
            early, headers = http(album, headers=visitor)
            assert b"No track list" in early and "no-store" in headers["Cache-Control"]
            digest = large_release(folder, edition)
            manifest(folder)
            sp.run([service.binary, *args], env=service.env, check=True, timeout=120)
            loading, headers = http(album, headers=visitor)
            assert "no-store" in headers["Cache-Control"] and "ETag" not in headers
            assert "X-Robots-Tag" not in headers
            path = re.search(rb'data-lookup="([^"]+)"', loading)[1].decode()
            with service.run("worker"):
                http(url + path, method="POST", headers={"Origin": url, "X-Heya-Local": "lookup"})
                eventually(lambda: json.loads(http(url + path)[0]) == "ready")
            ready, headers = http(album, headers=visitor)
            assert b"Late track" in ready and not stub.calls
            assert headers["Cache-Control"].startswith("public") and "ETag" in headers
    print("Release groups opened during bootstrap pick up tracks from the completed snapshot")
    status = json.loads(cli("musicbrainz", "status"))
    assert len(status["types"]) == 11 and status["gaps"] == 0
    assert sql("SELECT to_regnamespace('mb_index') IS NULL", "direct") == "t"
    assert sql("SELECT count(DISTINCT entity_id) FROM projection", "direct") == "2"
    assert json.loads(cli("musicbrainz", "get", "release", uid(8)))["title"] == "Released"
    assert json.loads(cli("musicbrainz", "get", "release", uid(902)))["title"] == "After"
    sp.run([service.binary, "musicbrainz", "get", "release", uid(901)], env=service.env,
           check=True, stdout=sp.DEVNULL, timeout=120)
    assert query(f"SELECT lower(hex(SHA256(body))) FROM direct.heya_musicbrainz "
                 f"WHERE mbid='{uid(901)}'") == digest
    print("ClickHouse · large release stored intact and readable between ordinary rows")
    print("Direct import · 11 types, late rejection, partial visibility, retry and no PostgreSQL mirror")


@contextlib.contextmanager
def clickhouse():
    password = secrets.token_hex(18)
    image = "clickhouse/clickhouse-server:26.8.34.13-alpine"
    container = sp.check_output([
        "docker", "run", "--rm", "-d", "--memory", "3g", "--cpus", "3",
        "--tmpfs", "/var/lib/clickhouse:size=1g", "--tmpfs", "/var/log/clickhouse-server:size=64m",
        "-p", "127.0.0.1::8123", "-e", "CLICKHOUSE_PASSWORD", image,
    ], env=dict(os.environ, CLICKHOUSE_PASSWORD=password), text=True).strip()
    try:
        port = sp.check_output(["docker", "port", container, "8123/tcp"], text=True).strip().split(":")[-1]
        origin = "http://127.0.0.1:" + port

        def query(sql):
            req = request.Request(origin, sql.encode(), headers={"X-ClickHouse-Key": password})
            with request.urlopen(req, timeout=30) as reply:
                return reply.read().decode().strip()

        def ready():
            try:
                return query("SELECT 1") == "1"
            except (OSError, error.URLError):
                return False
        eventually(ready)
        yield dict(HEYA_METADATA_CLICKHOUSE_URL=origin, HEYA_METADATA_CLICKHOUSE_PASSWORD=password,
                   HEYA_METADATA_MUSICBRAINZ_STORAGE="clickhouse"), query
    finally:
        sp.run(["docker", "stop", "-t", "3", container], check=True, stdout=sp.DEVNULL)


def run(base, sql, settings, query):
    sql("CREATE DATABASE metadata")
    service = Service("heya-metadata", base + "/metadata", **settings)
    service.cli("migrate")
    service.cli("archive", "init")
    with tempfile.TemporaryDirectory() as work:
        mirror(Path(work), service, sql)
        progressive(base, sql, settings, query, work, service.env)
    assert sql("SELECT to_regnamespace('mb_index') IS NULL", "metadata") == "t"
    original = int(query("SELECT count() FROM heya_musicbrainz"))
    assert original > 0
    service.cli("musicbrainz", "prune")
    assert int(query("SELECT count() FROM heya_musicbrainz")) == original
    state = json.loads(query("SELECT manifest FROM heya_mb_head FINAL FORMAT RawBLOB"))
    assert state["retired"]
    state["retired"] = dict.fromkeys(state["retired"], 1)
    state["version"] += 1
    query("INSERT INTO heya_mb_head FORMAT JSONEachRow\n" + json.dumps(
        {"id": 1, "version": state["version"], "manifest": json.dumps(state)}))
    service.cli("musicbrainz", "prune")
    assert 0 < int(query("SELECT count() FROM heya_musicbrainz")) < original
    assert json.loads(service.cli("musicbrainz", "status"))["storage"] == "clickhouse"
    token = service.cli("client", "add", "prototype").strip()
    stub = Stub()
    with stub.serve() as origin:
        service.env.update(HEYA_METADATA_FIXTURE_ORIGIN=origin, HEYA_METADATA_ARCHIVE_RAW="1",
                           HEYA_METADATA_MUSICBRAINZ_READ="true")
        stub.routes["/3/movie/77"] = {
            "id": 77, "title": "Synthetic", "raw-field": 42, "original_language": "en",
            "production_companies": [{"id": 22, "name": "Synthetic Pictures"}],
            "credits": {"cast": [{"id": 41, "name": "Actor", "character": "Role", "order": 1}]},
            "translations": {"translations": [{"iso_639_1": "da", "iso_3166_1": "DK",
                                                 "data": {"title": "Dansk", "overview": "En film."}}]}}
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            movie = api.fetch("movie", {"tmdb": "77"})
            gate = sql("UPDATE provider_gate SET next_start=now()+interval '5 minutes' WHERE provider='musicbrainz' RETURNING next_start", "metadata").splitlines()[0]
            # Unpublished placeholders can coincide only through a MusicBrainz URL.
            sql(f"""INSERT INTO entity(id,kind) VALUES ('{uid(51)}','artist'),('{uid(52)}','artist');
                INSERT INTO claim(kind,scheme,value,entity_id) VALUES
                  ('artist','musicbrainz','{uid(1)}','{uid(51)}'),('artist','deezer','381','{uid(52)}');
                INSERT INTO dependency(source,target) VALUES ('{movie}','{uid(51)}')""", "metadata")
            linked = json.loads(service.cli("musicbrainz","link-artists","--artist",movie))
            assert linked["joined"] == 1, linked
            assert sql(f"SELECT redirect FROM entity WHERE id='{uid(52)}'", "metadata") == uid(51)
            replay = json.loads(service.cli("musicbrainz", "link-artists", "--artist", movie))
            assert replay["joined"] == 0, replay
            artist = api.fetch("artist", {"musicbrainz": uid(1)})
            assert sql("SELECT next_start FROM provider_gate WHERE provider='musicbrainz'", "metadata") == gate
            assert api.get("/v1/catalog/" + artist)["record"]["title"] == "Latest"
            assert not stub.calls["/ws/2/artist/" + uid(1)]
            assert json.loads(service.cli("archive", "status"))["pending"] == 1
            service.cli("cron", "run", "clickhouse_flush")
            eventually(lambda: sql("select outcome from task_run where name='clickhouse_flush'", "metadata") == "completed")
        assert json.loads(service.cli("archive", "get", "tmdb", movie))["raw-field"] == 42
        service.cli("archive", "sample")
        service.cli("archive", "flush")
        assert json.loads(service.cli("archive", "status"))["pending"] == 0
        assert "raw-field" not in json.loads(service.cli("archive", "get", "tmdb", movie, "--normalized"))
        def stored():
            return sql("SELECT generation,md5(document::text),md5(facts::text) FROM source_record ORDER BY generation", "metadata")
        # A restore must preserve PostgreSQL numeric precision, even for
        # fields a newer producer added before this binary knew about them.
        sql("""UPDATE source_record SET facts=facts || '{"extra":0.12345678901234567890123}'::jsonb
               WHERE provider='tmdb' AND facts IS NOT NULL""", "metadata")
        assert sql("SELECT count(*) FROM source_record WHERE facts ? 'extra'", "metadata") == "1"
        before = stored()
        local = json.loads(service.cli("archive", "evidence", movie))
        assert "extra" in local[0]["body"]
        original = sql("SELECT entity_id,revision,md5(body::text),md5(links::text),md5(localized::text) FROM projection ORDER BY entity_id", "metadata")
        service.cli("archive", "enable")
        service.cli("archive", "backfill")
        assert "Verified 2" in service.cli("archive", "verify")
        assert stored() != before
        assert query("SELECT count() FROM heya_relationships WHERE relation='studio'") == "1"
        assert len(json.loads(service.cli("archive", "analytics"))) == 2
        evidence = json.loads(service.cli("archive", "evidence", movie))
        assert evidence == local
        assert evidence[0]["body"]["title"] == "Synthetic"
        for entity in (movie, artist):
            service.cli("catalog", "rebuild", entity)
        assert sql("SELECT entity_id,revision,md5(body::text),md5(links::text),md5(localized::text) FROM projection ORDER BY entity_id", "metadata") == original
        # A missing archive blocks a rebuild but leaves published pages available.
        saved = service.env["HEYA_METADATA_CLICKHOUSE_URL"]
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = "http://127.0.0.1:1"
        service.cli("catalog", "rebuild", movie, success=False)
        with service.run("serve") as url:
            api = Api(url, token)
            assert api.get("/v1/catalog/" + movie + "?language=da")["record"]["title"] == "Dansk"
        offloaded = stored()
        service.cli("archive", "restore", success=False)
        assert stored() == offloaded
        assert sql("SELECT hybrid FROM service_identity", "metadata") == "f"
        assert sql("SELECT next_run IS NULL FROM task_schedule WHERE name='clickhouse_flush'", "metadata") == "t"
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = saved
        # A mismatched backup must neither restore partial data from this
        # batch nor restart delivery against unverified observations.
        original_hash = sql("SELECT encode(archive_sha,'hex') FROM source_record WHERE provider='tmdb'", "metadata")
        sql("UPDATE source_record SET archive_sha=sha256('mismatch'::bytea) WHERE provider='tmdb'", "metadata")
        for action in ("verify", "enable", "restore"):
            service.cli("archive", action, success=False)
            assert stored() == offloaded
            assert sql("SELECT hybrid FROM service_identity", "metadata") == "f"
        sql(f"UPDATE source_record SET archive_sha=decode('{original_hash}','hex') WHERE provider='tmdb'", "metadata")
        service.cli("archive", "restore")
        assert stored() == before
        assert sql("select count(*) from source_record where archive_id is not null", "metadata") == "0"
        assert "Restored 0" in service.cli("archive", "restore")
        print("ClickHouse · offline MB, raw and normalized data, graph, history, translations, outage and lossless restore")
    sql("CREATE DATABASE catalogue")
    service = Service("heya-metadata", base + "/catalogue", **settings, HEYA_METADATA_CATALOG_STORAGE="clickhouse")
    service.cli("migrate")
    service.cli("archive", "enable")
    paging(service)
    from musicbrainz_ui import check
    token = service.cli("client", "add", "catalogue").strip()
    stub = Stub()
    with stub.serve() as origin, tempfile.TemporaryDirectory() as cache:
        service.env.update(HEYA_METADATA_FIXTURE_ORIGIN=origin, HEYA_METADATA_ENABLED="fanart,deezer,coverart",
                           HEYA_METADATA_IMAGE_CACHE_DIR=cache)
        # Register capabilities first, then exercise reads while workers are offline.
        with service.run("worker"):
            eventually(lambda: sql("SELECT count(*) FROM provider_gate WHERE automatic", "catalogue") == "3")
        with service.run("serve") as url:
            check(url, service, token, stub, lambda q: sql(q, "catalogue"))


def linked_records(base, sql, settings, query):
    from linked import run as linked

    sql("CREATE DATABASE linked_test")
    query("CREATE DATABASE linked_test")
    stub = Stub()
    with stub.serve() as origin:
        service = Service("heya-metadata", base + "/linked_test", **settings,
                          HEYA_METADATA_CLICKHOUSE_DATABASE="linked_test",
                          HEYA_METADATA_CATALOG_STORAGE="clickhouse",
                          HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        service.cli("archive", "enable")
        linked(service, lambda q: sql(q, "linked_test"), stub)


if __name__ == "__main__":
    with postgres(storage="512m") as (base, sql), clickhouse() as (settings, query):
        run(base, sql, settings, query)
        from provider_storage import run as providers
        from search_ch import run as search
        providers(base, sql, settings, query)
        linked_records(base, sql, settings, query)
        search(base, sql, settings, query)
