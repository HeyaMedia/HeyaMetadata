"""Standalone and embedded scheduler, cross-replica delivery and refresh budgets."""
from concurrent.futures import ThreadPoolExecutor
import json
from catalog import Api, Service, Stub, eventually, postgres
from acceptance import http


def run(base, execute, provider, origin):
    def sql(statement):
        return execute(statement, "metadata")

    service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin,
                      HEYA_METADATA_REFRESH_PROVIDERS="tmdb", HEYA_METADATA_ARCHIVE_RAW="1")
    cli = service.cli
    cli("migrate")
    assert [r["name"] for r in json.loads(cli("cron", "list")) if r["next_run"]] == ["cleanup"]
    cli("cron", "set", "refresh", "not a schedule", success=False)
    cli("cron", "set", "refresh", "1 4 * * *")
    cli("cron", "pause", "refresh")
    assert sql("select count(*) from task_schedule where next_run is not null") == "1"
    with ThreadPoolExecutor(max_workers=4) as threads:
        list(threads.map(lambda _: cli("cron", "once"), range(4)))
    assert sql("select count(*) from task_run") == "1"
    cli("cron", "run", "cleanup", success=False)
    sql("update task_schedule set next_run=now()-interval '10 days' where name='cleanup'")
    with service.run("cron"):
        eventually(lambda: sql("select count(*) from task_schedule where next_run>now()") == "1")
    assert sql("select count(*) from task_run") == "1"
    assert sql("select state from river_job where kind='maintenance'") == "available"
    with service.run("worker"):
        eventually(lambda: sql("select outcome from task_run") == "completed")
        cli("cron", "run", "musicbrainz_snapshot")
        eventually(lambda: sql("select outcome from task_run where name='musicbrainz_snapshot'") == "failed")
    assert len(json.loads(cli("cron", "history"))) == 2

    token = cli("client", "add", "scheduler").strip()
    service.env.update(HEYA_METADATA_CRON="true", HEYA_METADATA_WORKER="true")
    cli("cron", "resume", "refresh")
    sql("update task_schedule set next_run=now()-interval '1 day' where name='cleanup'")
    with service.run("serve", local_catalog=True) as url:
        api = Api(url, token)
        assert b'Scheduled work' in http(url + '/status')[0]
        eventually(lambda: sql("select count(*) from task_run where outcome='completed'") == "2")
        provider.routes["/3/movie/77"] = {"id": 77, "title": "Original", "upstreamOnly": True}
        api.wait(api.post("/v1/discoveries", {"kind": "movie", "ids": {"tmdb": "77"}}, 202))
        assert sql("select body::jsonb->>'upstreamOnly' from archive_pending") == "true"
        provider.routes["/3/movie/77"] = {"id": 77, "title": "New", "preview": "private"}
        sql("update source_record set checked_at=now()-interval '31 days',fresh_until=now()-interval '1 day'")
        sql("update provider_gate set next_start=now() where provider='tmdb'")
        cli("cron", "run", "refresh")
        eventually(lambda: sql("select document->>'title' from source_record where external='77'") == "New")
        assert sql("select count(*) from archive_pending") == "1"
        assert sql("select affected from task_run where name='refresh'") == "1"
        assert provider.calls["/3/movie/77"] == 2
        cli("archive", "flush", success=False)
        assert sql("select count(*) from archive_pending") == "1"
        assert len(api.get("/stats")["schedules"]) == 6
    print("Scheduler · separate and embedded, UTC, coalescing, concurrent producers, River failure, bounded refresh and archive outage")


if __name__ == "__main__":
    fixture = Stub()
    with postgres() as (base, execute), fixture.serve() as origin:
        execute("CREATE DATABASE metadata")
        run(base, execute, fixture, origin)
