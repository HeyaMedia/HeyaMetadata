"""Opt-in ClickHouse + PostgreSQL prototype test. Only disposable services."""
import contextlib
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile
from urllib import request, error
from catalog import Api, Service, Stub, eventually, postgres
from musicbrainz import run as mirror, uid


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
    assert sql("SELECT count(*) FROM mb_index.document", "metadata") == "0"
    original = int(query("SELECT count() FROM heya_musicbrainz"))
    assert original > 0
    service.cli("musicbrainz", "prune")
    assert int(query("SELECT count() FROM heya_musicbrainz")) == original
    sql("UPDATE mb_index.clickhouse_batch SET retired_at=now()-interval '25 hours' WHERE retired_at IS NOT NULL", "metadata")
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
        before = stored()
        original = sql("SELECT entity_id,revision,md5(body::text),md5(links::text),md5(localized::text) FROM projection ORDER BY entity_id", "metadata")
        service.cli("archive", "enable")
        service.cli("archive", "backfill")
        assert "Verified 2" in service.cli("archive", "verify")
        assert stored() != before
        assert query("SELECT count() FROM heya_relationships WHERE relation='studio'") == "1"
        assert len(json.loads(service.cli("archive", "analytics"))) == 2
        evidence = json.loads(service.cli("archive", "evidence", movie))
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
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = saved
        service.cli("archive", "restore")
        assert stored() == before
        assert sql("select count(*) from source_record where archive_id is not null", "metadata") == "0"
        print("ClickHouse · offline MB, raw and normalized data, graph, history, translations, outage and lossless restore")


if __name__ == "__main__":
    with postgres(storage="512m") as (base, sql), clickhouse() as (settings, query):
        run(base, sql, settings, query)
