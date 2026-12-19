"""Stress and failure rehearsal, with local-only providers and an ephemeral database."""

import threading
import time
from concurrent.futures import ThreadPoolExecutor

from catalog import (
    Api,
    Service,
    Stub,
    eventually,
    mbid,
    postgres,
)


def flood(clients, stub, sql):
    stub.routes["/3/movie/603"] = {
        "id": 603,
        "title": "Fixture",
        "credits": {"cast": [{"id": 321, "name": "Fixture actor"}]},
    }

    def enqueue(i):
        return clients[i % 10].post("/v1/discoveries", {"kind": "movie", "ids": {"tmdb": "603"}}, 202)

    with ThreadPoolExecutor(max_workers=16) as threads:
        receipts = list(threads.map(enqueue, range(1000)))
    assert receipts == receipts[:10] * 100
    assert len({r["request_id"] for r in receipts}) == 10
    assert sql("SELECT count(*) FROM river_job") == "1"
    for i, client in enumerate(clients):
        client.get("/v1/requests/" + receipts[(i + 1) % 10]["request_id"], code=404)
    return receipts[0]


def replay(api, stub, sql):
    assert sum(stub.calls.values()) == 1
    assert sql("SELECT count(*) FROM catalog_change") == "1"
    assert sql("SELECT count(*) FROM dependency") == "1"
    print("Fan-in · 1,000 submissions, 10 private receipts, 2 workers, 1 HTTP call, 1 change, 1 credit")
    # Seed warm identities by copying the normalized shape of the first real publication.
    sql("""CREATE TEMP TABLE seed AS SELECT n::text AS external,gen_random_uuid() AS id FROM generate_series(10000,19999) n;
        INSERT INTO entity(id,kind) SELECT id,'movie' FROM seed;
        INSERT INTO claim(kind,scheme,value,entity_id) SELECT 'movie','tmdb',external,id FROM seed;
        INSERT INTO projection(entity_id,language,revision,body,links,names)
            SELECT id,'en-US',1,
                jsonb_set(jsonb_set(body,'{id}',to_jsonb(id)),'{ids,tmdb}',to_jsonb(external)),
                '[]',names FROM seed CROSS JOIN projection;
        INSERT INTO source_record(provider,kind,external,language,document,revision,fresh_until,generation,requested_by,state,deadline,entity_id)
            SELECT 'tmdb','movie',external,'en-US',jsonb_build_object('id',external::int,'title','Fixture'),1,
            now()+interval '1 day',gen_random_uuid(),gen_random_uuid(),'ready',now(),id FROM seed""")
    ids = sql(
        "SELECT entity_id FROM claim WHERE scheme='tmdb' AND kind='movie' AND value<>'603'"
    ).splitlines()
    assert len(ids) == 10000
    start = time.monotonic()

    def compare(i):
        result = api.post("/v1/batch", {"items": [{"id": key, "revision": 1} for key in ids[i : i + 100]]})
        assert len(result) == 100 and all(item["state"] == "unchanged" for item in result)

    with ThreadPoolExecutor(max_workers=8) as threads:
        list(threads.map(compare, range(0, 10000, 100)))
    print(f"Replay · 10,000 saved revisions in {time.monotonic() - start:.2f}s")

    def ensure(i):
        result = api.post(f"/v1/movies/tmdb/{i}/ensure")
        assert result["revision"] == 1 and result["movie"]["id"] == i

    with ThreadPoolExecutor(max_workers=12) as threads:
        list(threads.map(ensure, range(10000, 20000)))
    sql("UPDATE source_record SET fresh_until=now()-interval '1 second'")
    time.sleep(3.2)
    assert sum(stub.calls.values()) == 1
    assert sql("SELECT count(*) FROM river_job") == "1"
    assert sql("SELECT count(*) FROM catalog_change") == "1"
    print(
        "Expiry · 10,000 warm ensures, then 10,001 expired entries with no demand, zero extra calls, jobs or changes"
    )


def starvation(api, stub, sql, cli):
    # Accelerate the simulated provider clock inside this database only.
    sql("UPDATE provider_gate SET interval_ms=1 WHERE provider='musicbrainz'")

    def artist(i):
        return {"kind": "artist", "ids": {"musicbrainz": mbid(i)}}

    for i in range(1, 27):
        stub.routes["/ws/2/artist/" + mbid(i)] = {"id": mbid(26), "name": "Healthy"}
        result = api.post("/v1/discoveries", artist(i), 202)
        state = api.wait(result, "failed" if i < 26 else "ready")
        assert state["attempts"] == 1
    for i in range(1, 26):
        api.post("/v1/discoveries", artist(i), 409)
    cli("provider", "pause", "--source", "musicbrainz")
    api.post("/v1/discoveries", artist(27), 503)
    cli("provider", "resume", "--source", "musicbrainz")
    sql("UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='musicbrainz'")
    stub.routes["/ws/2/artist/" + mbid(27)] = {"id": mbid(27), "name": "Deferred"}
    waiting = api.post("/v1/discoveries", artist(27), 202)
    eventually(lambda: sql("SELECT deferred FROM source_record WHERE external='" + mbid(27) + "'") == "t")
    count = sql("SELECT count(*) FROM river_job")
    time.sleep(3.2)
    assert sql("SELECT count(*) FROM river_job") == count
    sql("UPDATE provider_gate SET next_start=now() WHERE provider='musicbrainz'")
    api.wait(waiting)
    assert all(stub.calls["/ws/2/artist/" + mbid(i)] == 1 for i in range(1, 28))
    print(
        "Fairness · 25 bad artists stay parked, #26 publishes, #27 waits out a cooldown without repeated River jobs"
    )


def failures(api, stub, sql, cli):
    def lookup(i, code):
        return api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": str(i)}}, code)

    stub.routes["/3/tv/775"] = (503, {})
    result = lookup(775, 202)
    for n in (1, 2):
        eventually(
            lambda n=n: (
                sql("SELECT attempts FROM source_record WHERE external='775' AND state='queued'") == str(n)
            )
        )
        sql("UPDATE river_job SET scheduled_at=now(),state='available' WHERE state='scheduled'")
    assert api.wait(result, "failed")["attempts"] == 3
    assert stub.calls["/3/tv/775"] == 3
    lookup(775, 409)
    stub.routes["/3/tv/775"] = {"id": 775, "name": "Recovered"}
    cli("catalog", "retry-source", '{"kind":"tv","ids":{"tmdb":"775"}}')
    eventually(lambda: sql("SELECT state FROM source_record WHERE external='775'") == "ready")
    assert lookup(775, 200)["state"] == "resolved"
    release = threading.Event()

    def blocked(query):
        release.wait(10)
        return {"id": 776, "name": "Late response"}

    stub.routes["/3/tv/776"] = blocked
    decision = lookup(776, 202)
    eventually(lambda: stub.calls["/3/tv/776"] == 1)
    sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE external='776'")
    release.set()
    eventually(lambda: sql("SELECT count(*) FROM river_job WHERE state='running'") == "0")
    assert sql("SELECT count(*) FROM claim WHERE value='776'") == "0"
    assert api.get("/v1/requests/" + decision["request_id"])["attempts"] == 1
    print(
        "Failures · 503 stops after three charges, explicit retry succeeds, late HTTP result cannot publish"
    )


def limits(api, stub, sql, service):
    # A prolific cast, a self-reference and a high-cardinality discography must stay local.
    stub.routes["/3/tv/801"] = {
        "id": 801,
        "name": "Huge",
        "aggregate_credits": {
            "cast": [
                {"id": 800000 + i, "name": "Same name", "roles": [{"character": f"Role {i}"}]}
                for i in range(2500)
            ]
        },
        "recommendations": {"results": [
            {"media_type": "tv", "id": 801, "name": "Huge"},
            {"media_type": "tv", "id": 805, "name": "Neighbor"},
        ]},
    }
    stub.routes["/3/tv/802"] = {"id": 802, "name": "x" * (2 * 1024 * 1024)}
    for season in (1, 2):
        stub.routes[f"/3/tv/801/season/{season}"] = {
            "id": 802 + season, "name": "Long season", "season_number": season,
            "episodes": [{"episode_number": 1, "season_number": season, "name": "First",
                          "guest_stars": [{"biography": "x" * (season * 2 * 1024 * 1024)}]}],
        }
    stub.routes["/ws/2/artist/" + mbid(91)] = {
        "id": mbid(91),
        "name": "Prolific",
        "release-groups": [{"id": mbid(9000 + i), "title": f"Record {i}"} for i in range(1000)],
    }
    before = sum(stub.calls.values())
    with service.run("worker"), service.run("worker"):
        show = api.fetch("tv", {"tmdb": "801"})
        path = "/v1/catalog/" + show
        assert api.get(path)["record"]["counts"]["cast"] == 2500
        assert len(api.get(path + "/links?relation=cast&limit=100&offset=2400")["links"]) == 100
        api.get(path + "/links?limit=101", code=400)
        recommendations = api.get(path + "/links?relation=recommendation")["links"]
        assert [link["target"]["value"] for link in recommendations] == ["805"]
        assert recommendations[0]["entity_id"] != show
        assert not stub.calls["/3/tv/805"]
        artist = api.fetch("artist", {"musicbrainz": mbid(91)})
        assert api.get("/v1/catalog/" + artist)["record"]["counts"]["release_group"] == 1000
        big = api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": "802"}}, 202)
        assert api.wait(big, "failed")["error_code"] == "invalid_response"
        long_season = api.fetch("season", {"tmdb_order": "801/1"})
        assert api.get("/v1/catalog/" + long_season)["record"]["counts"]["episode"] == 1
        too_big = api.post("/v1/discoveries", {"kind": "season", "ids": {"tmdb_order": "801/2"}}, 202)
        assert api.wait(too_big, "failed")["error_code"] == "invalid_response"
        assert sum(stub.calls.values()) == before + 5
        assert sql("SELECT count(*) FROM source_record WHERE state IN ('queued','running')") == "0"
    print(
        "Limits · 2,500 cast references, 1,000 releases, self-link filtered, page cap and oversized response rejected"
    )


def crashes(api, stub, sql, service):
    def lookup(n, code=202):
        return api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": str(n)}}, code)

    stub.routes["/3/tv/901"] = {"id": 901, "name": "Before call"}
    stub.routes["/3/tv/902"] = {"id": 902, "name": "During commit"}
    sql("UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='tmdb'")
    count = sql("SELECT count(*) FROM river_job")
    with service.run("worker", crash=True):
        job = lookup(901)
        assert sql("SELECT count(*) FROM river_job") == count
    assert api.get("/v1/requests/" + job["request_id"])["attempts"] == 0
    sql("UPDATE provider_gate SET next_start=now() WHERE provider='tmdb'")
    with service.run("worker", crash=True):
        api.wait(job)
        assert stub.calls["/3/tv/901"] == 1
        sql("""CREATE FUNCTION block_publication() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM pg_sleep(4); RETURN NEW; END $$;
            CREATE TRIGGER hold_write BEFORE INSERT ON projection FOR EACH ROW EXECUTE FUNCTION block_publication()""")
        checkpoint = sql("SELECT head FROM stream")
        mid = lookup(902)
        eventually(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event='PgSleep'") == "1")
    sql("DROP TRIGGER hold_write ON projection; DROP FUNCTION block_publication()")
    assert sql("SELECT head FROM stream") == checkpoint
    assert sql("SELECT count(*) FROM claim WHERE value='902'") == "0"
    sql("UPDATE source_record SET lease_until=now()-interval '1 second' WHERE external='902'")
    with service.run("worker"):
        assert api.wait(mid, "failed")["attempts"] == 1
        lookup(902, 409)
        assert stub.calls["/3/tv/902"] == 1
        service.cli("catalog", "retry-source", '{"kind":"tv","ids":{"tmdb":"902"}}')
        eventually(lambda: sql("SELECT head FROM stream") == str(int(checkpoint) + 1))
        assert stub.calls["/3/tv/902"] == 2

        # Server holds a connection beyond the ten-second HTTP limit. Avoid performing a real retry.
        def slow(query):
            time.sleep(11)
            return {"id": 903, "name": "Late"}

        stub.routes["/3/tv/903"] = slow
        missed = lookup(903)
        eventually(lambda: stub.calls["/3/tv/903"] == 1)
        sql("UPDATE source_record SET deadline=now()+interval '13 seconds' WHERE external='903'")
        status = api.wait(missed, "failed")
        assert status["error_code"] == "upstream_unavailable" and status["attempts"] == 1
        assert stub.calls["/3/tv/903"] == 1
    print(
        "Crashes · no charge before dispatch, mid-publication rollback, single retry event, real ten-second timeout"
    )


def quotas(clients, sql):
    # A deliberately closed gate should not create a River job per waiting request.
    sql("UPDATE provider_gate SET next_start=now()+interval '1 hour' WHERE provider='tmdb'")
    count = sql("SELECT count(*) FROM river_job")

    def submit(i):
        return clients[i % 5].post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": str(30000 + i)}}, 202)

    with ThreadPoolExecutor(max_workers=10) as threads:
        rows = list(threads.map(submit, range(500)))
    clients[9].post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": "999888"}}, 429)
    assert rows[0] == submit(0)
    assert sql("SELECT count(*) FROM source_record WHERE state='queued' AND deferred") == "500"
    assert sql("SELECT count(*) FROM river_job") == count
    print("Admission · 500 deferred requests, one new key rejected, duplicates still join, no River churn")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        sql = lambda s: execute(s, "metadata")
        with service.run("serve") as url:
            clients = [Api(url, service.cli("client", "add", f"server-{i}").strip()) for i in range(10)]
            api = clients[0]
            job = flood(clients, stub, sql)
            with service.run("worker"), service.run("worker"):
                api.wait(job)
                replay(api, stub, sql)
                starvation(api, stub, sql, service.cli)
                failures(api, stub, sql, service.cli)
            limits(api, stub, sql, service)
            crashes(api, stub, sql, service)
            quotas(clients, sql)
