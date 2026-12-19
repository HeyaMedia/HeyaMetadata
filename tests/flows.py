"""Two installations, shared provider work and independent recovery on disposable databases."""

import json
import uuid
from acceptance import BACKEND
from catalog import Api, Stub, Service, postgres, eventually, mbid


def intent(kind, ids=None, sections=(), **hints):
    return {
        "key": str(uuid.uuid4()),
        "evidence": {"kind": kind, "ids": ids or {}, **hints},
        "sections": list(sections),
    }


def outcome(api, lookup, state="ready"):
    def done():
        row = api.get("/v1/lookups/" + lookup["request_id"])
        if row["state"] == "pending":
            return None
        assert row["state"] == state, row
        return row

    return eventually(done)


def private_flow(service, a, b, stub, sql, local):
    path = "/v1/lookups"
    first = a.get("/v1/completions")
    second = b.get("/v1/completions")
    assert first["head"] == 0 and first["stream_id"] != second["stream_id"]
    a.get("/v1/completions?stream_id=" + second["stream_id"], code=409)
    changes = a.get("/v1/changes")
    for feed, own, foreign in (("changes", changes, first), ("completions", first, changes)):
        base = "/v1/" + feed
        for invalid in ("after=1", "limit=0", "limit=501", "after=-1"):
            assert a.get(f"{base}?{invalid}", code=400)["code"] == "invalid_parameters"
        assert a.get(f"{base}?stream_id={foreign['stream_id']}", code=409)["code"] == "reset_cursor"
        assert a.get(f"{base}?stream_id={own['stream_id']}&after=1", code=409)["code"] == "reset_cursor"
    sql("UPDATE provider_gate SET next_start=now()+interval '20 minutes' WHERE provider='musicbrainz'")
    stub.routes["/artist/1234"] = {"id": 1234, "name": "First store", "nb_fan": 22}
    artist_url = "https://www.deezer.com/artist/1234"

    def reverse(q):
        assert q["resource"] == [artist_url] and q["inc"] == ["artist-rels"]
        return {"resource": artist_url, "relations": [{"artist": {"name": "Artist", "id": mbid(17)}}]}

    stub.routes["/ws/2/url"] = reverse
    stub.routes["/ws/2/artist/" + mbid(17)] = {
        "id": mbid(17),
        "name": "Artist",
        "type": "Person",
        "relations": [
            {"type": "streaming", "url": {"resource": artist_url}},
            {"type": "streaming", "url": {"resource": "https://music.apple.com/jp/artist/789"}},
        ],
    }
    stub.routes["/lookup"] = {
        "results": [
            {"wrapperType": "artist", "artistId": 789, "artistName": "Artist"},
            {"wrapperType": "collection", "artistId": 789, "collectionId": 787, "collectionName": "An album"},
        ]
    }
    request = intent("artist", {"deezer": "1234"}, ["musicbrainz", "apple"])
    left, headers = a.send(path, request, 202)
    assert headers["Location"] == path + "/" + left["request_id"] and headers["Retry-After"] == "2"
    assert left == a.post(path, request, 202)
    b.get(headers["Location"], code=404)
    right = b.post(path, request, 202)
    assert left != right
    a.post(path, {**request, "sections": []}, 409)
    if local:
        artist = json.dumps(request["evidence"])
        args = ("enqueue", "album artist", artist, "--section", "musicbrainz,apple")
        saved = local(*args)
        assert saved["state"] == "queued" and local(*args)["intent"] == saved["intent"]
        assert local("sync")["submitted"] == 1
        queued = local("cached", "album artist")
        assert queued["state"] == "pending" and queued["request_id"] not in (
            left["request_id"],
            right["request_id"],
        )
    assert sql("SELECT count(*) FROM source_record") == "1"
    with service.run("worker"), service.run("worker"):
        answer = outcome(a, left)
        uid = answer["entity_id"]
        assert uid == outcome(b, right)["entity_id"]
        url = "/v1/catalog/" + uid
        assert a.get(url)["revision"] == 1 and stub.calls["/artist/1234"] == 1
        if local:
            assert local("sync")["completed"] == 1
            bound = local("cached", "album artist")
            assert bound["entity_id"] == uid and bound["snapshot"]["revision"] == 1
        for api, ticket in [(a, left), (b, right)]:
            mine = api.get("/v1/completions")
            assert mine["head"] == mine["next"] == 1
            assert mine["completions"] == [
                {"seq": 1, "result": {**answer, "request_id": ticket["request_id"]}}
            ]
        assert a.post(path, request) == answer
        cached, h = a.send(path, intent("artist", {"deezer": "1234"}))
        assert cached["entity_id"] == uid and h["Location"] == url
        assert stub.calls["/ws/2/url"] == 0
        assert a.get("/v1/changes")["head"] == 1
        sql(
            "UPDATE provider_gate SET next_start=now(),interval_ms=10 WHERE provider='musicbrainz'; UPDATE lookup_extra SET due=now() WHERE generation IS NULL"
        )
        eventually(lambda: a.get(url)["revision"] == 3)
        assert a.get(url)["record"]["counts"]["store_release"] == 1
        assert stub.calls["/ws/2/url"] == stub.calls["/lookup"] == stub.calls["/ws/2/artist/" + mbid(17)] == 1
        assert a.get("/v1/completions")["head"] == 1
        changes = a.get("/v1/changes")["changes"]
        assert [x["revision"] for x in changes] == [1, 2, 3]
        if local:
            assert local("sync")["reads"] == 1
            latest = local(*args)
            assert latest["snapshot"]["revision"] == 3 and latest["outcome"] == bound["outcome"]
            assert local("sync")["reads"] == 0
        assert all(x["entity_id"] == uid and "request_id" not in x for x in changes)
        sql("UPDATE source_record SET fresh_until=now() WHERE provider='deezer'")
        again = a.post(url + "/ensure?section=deezer", code=202)
        a.wait(again)
        assert a.get(url)["revision"] == 3 and a.get("/v1/changes")["head"] == 3
        assert a.get(headers["Location"]) == answer
        print(
            "Private lookups · two private requests, one first fetch, stable outcome, late MusicBrainz and Apple, unchanged refresh"
        )
        stub.routes["/3/search/person"] = {
            "results": [{"id": 123, "name": "Alex"}, {"id": 124, "name": "Alex"}]
        }
        decision = outcome(
            a, a.post(path, intent("person", query="Alex", upstream=True), 202), "needs_selection"
        )
        assert len(decision["candidates"]) == 2 and stub.calls["/3/person/123"] == 0
        choice = {**intent("person"), "candidate": decision["candidates"][0]["candidate"]}
        b.post(path, choice, 404)
        stub.routes["/3/person/123"] = {"id": 123, "name": "Alex"}
        chosen = outcome(a, a.post(path, choice, 202))
        assert a.get("/v1/catalog/" + chosen["entity_id"])["record"]["ids"]["tmdb"] == "123"
        assert a.post(path, choice) == chosen
        stub.routes["/3/tv/994"] = {"id": 999, "name": "Wrong record"}
        failed = outcome(a, a.post(path, intent("tv", {"tmdb": "994"}), 202), "failed")
        assert failed["error_code"] == "invalid_response"
        outcome(a, a.post(path, intent("tv", {"tmdb": "998"}), 202), "no_match")
        page = a.get("/v1/completions?limit=2")
        assert page["head"] == 5 and page["next"] == 2
        more = a.get(f"/v1/completions?stream_id={page['stream_id']}&after=2")
        assert [event["seq"] for event in more["completions"]] == [3, 4, 5]
        assert b.get("/v1/completions")["head"] == 1 and a.get("/v1/changes")["head"] == 4
        print(
            "Selection · scoped candidate, missing and failed outcomes, pagination and no false publication"
        )

    # Expire only the first two completions for one installation. Cursor 2
    # remains valid. A new reader starts at 2, while cursor 1 needs recovery.
    sql(f"""UPDATE lookup_request SET finished_at=now()-interval '31 days'
            WHERE client_id=(SELECT client_id FROM completion_stream WHERE id='{first["stream_id"]}')
              AND seq<=2""")
    with service.run("worker"):
        eventually(lambda: sql(f"SELECT floor FROM completion_stream WHERE id='{first['stream_id']}'") == "2")
        stream = "/v1/completions?stream_id=" + first["stream_id"]
        assert a.get(stream + "&after=1", code=409)["code"] == "reset_cursor"
        assert a.get("/v1/completions") == a.get(stream + "&after=2") == more
        end = a.get(stream + "&after=5")
        assert end["next"] == end["head"] == 5 and not end["completions"]
        assert b.get("/v1/completions")["completions"][0]["seq"] == 1


def local_flow(service, a, stub, heya, local, db, sql):
    def cached(item):
        return local("cached", item)

    def queue(item, kind, ids, **kw):
        return local("enqueue", item, json.dumps(dict(kind=kind, ids=ids, **kw)))

    stub.routes["/shows/299"] = {"id": 299, "name": "Unlinked show"}
    stub.routes["/3/tv/990"] = {"id": 990, "name": "Series"}
    stub.routes["/3/search/person"] = {"results": [{"id": 456, "name": "Kim"}, {"id": 457, "name": "Kim"}]}
    stub.routes["/3/person/456"] = {"id": 456, "name": "Kim"}
    queue("series", "tv", {"tvmaze": "299"})
    queue("another copy", "tv", {"tvmaze": "299"})
    queue("actor", "person", {}, query="Kim", upstream=True)
    queue("miss", "tv", {"tmdb": "997"})
    # Kill Heya after submission, with every provider still stopped.
    with heya.run("worker", crash=True):
        eventually(lambda: db("SELECT count(*) FROM metadata_item WHERE state='pending'") == "4")
    pending = cached("series")
    assert pending["request_id"] != cached("another copy")["request_id"]
    db("""UPDATE metadata_item SET local_edits='{"title":"Local title"}' WHERE local_id='series'""")
    old = db("SELECT private_id||'/'||catalog_id FROM metadata_sync")
    with service.run("worker"):
        eventually(lambda: sql("SELECT count(*) FROM lookup_request WHERE outcome IS NULL") == "0")
        service.cli("catalog", "reset-stream")
        # Both cursors now give 409. Recover by status and a batch comparison.
        report = local("sync")
        assert report["completed"] == 4 and report["reads"] == 2, report
        assert db("SELECT private_id||'/'||catalog_id FROM metadata_sync") != old
        original = cached("series")
        loser = original["entity_id"]
        assert loser == cached("another copy")["entity_id"] and stub.calls["/shows/299"] == 1
        assert original["snapshot"]["record"]["title"] == "Unlinked show"
        assert cached("miss")["state"] == "no_match"
        actor = cached("actor")
        assert actor["state"] == "needs_selection" and not actor["entity_id"]
        heya.cli("metadata", "select", "actor", str(uuid.uuid4()), success=False)
        local("select", "actor", actor["outcome"]["candidates"][0]["candidate"])
        with heya.run("worker"):
            eventually(lambda: cached("actor")["snapshot"])
        assert (
            queue("actor", "person", {}, query="Kim", upstream=True)["snapshot"]["record"]["ids"]["tmdb"]
            == "456"
        )
        local_match = queue("cast", "person", {}, query="Kim")
        assert local_match["state"] == "queued"
        local("sync")
        choice = cached("cast")["outcome"]["candidates"][0]["id"]
        local("select", "cast", choice)
        assert local("sync")["reads"] == 1
        assert cached("cast")["entity_id"] == cached("actor")["entity_id"]
        print(
            "Heya · offline intents, restart, two expired cursors, private and catalogue selection, shared snapshots"
        )

        winner = a.fetch("tv", {"tmdb": "990"})
        service.cli(
            "catalog",
            "correct",
            "merge",
            loser,
            "--target",
            winner,
            "--actor",
            "fixture",
            "--reason",
            "confirmed",
        )
        assert local("sync")["reads"] == 1
        latest = cached("series")
        assert latest["entity_id"] == winner and latest["snapshot"]["record"]["title"] == "Series"
        assert latest["local_edits"] == {"title": "Local title"}
        # Replay older events and a committed-but-unread snapshot after a crash.
        db(
            "UPDATE metadata_sync SET catalog_after=0,private_after=0; UPDATE metadata_snapshot SET wanted=true"
        )
        reads = local("sync")["reads"]
        assert reads == 3 and cached("series") == latest
        assert local("sync")["reads"] == 0
        queue("series", "tv", {"tmdb": "997"})
        local("sync")
        assert cached("series")["state"] == "no_match" and cached("series")["snapshot"] == latest["snapshot"]
        service.cli("catalog", "correct", "retire", winner, "--actor", "fixture", "--reason", "withdrawn")
        assert local("sync")["reads"] == 0
        assert cached("another copy")["state"] == "deleted" and cached("series")["snapshot"] is None
        assert cached("series")["local_edits"] == {"title": "Local title"}
        assert a.post("/v1/lookups", intent("tv", {"tmdb": "990"}))["state"] == "no_match"
        print(
            "Heya · tracked changes, redirect, conditional reads, replay, parked miss, retirement and local edits"
        )
        # A first read must survive an already-advanced change cursor and
        # take the latest revision. Then request a translation of the same ID.
        stub.routes["/3/tv/2100"] = {"id": 2100, "name": "First"}
        queue("english", "tv", {"tmdb": "2100"})
        local("sync")
        ticket = cached("english")["request_id"]
        eventually(lambda: sql(f"SELECT outcome IS NOT NULL FROM lookup_request WHERE id='{ticket}'") == "t")
        uid = sql(f"SELECT outcome->>'entity_id' FROM lookup_request WHERE id='{ticket}'")
        url = "/v1/catalog/" + uid
        stub.routes["/3/tv/2100"] = lambda q: {
            "id": 2100,
            "name": "Dansk" if q["language"] == ["da-DK"] else "Updated",
            "translations": {"translations": [
                {"iso_639_1": "ja", "iso_3166_1": "JP", "data": {"name": "作品"}}
            ]},
        }
        sql("UPDATE source_record SET fresh_until=now() WHERE provider='tmdb' AND external='2100'")
        a.wait(a.post(url + "/ensure", code=202))
        db(f"UPDATE metadata_sync SET catalog_after={a.get('/v1/changes')['head']}")
        local("sync")
        assert cached("english")["snapshot"]["revision"] == 2
        queue("danish", "tv", {"tmdb": "2100"}, language="da-DK")
        local("sync")
        assert cached("danish")["snapshot"]["record"]["language"] == "en-US"
        a.wait(a.post(url + "/ensure?language=da-DK", code=202))
        local("sync")
        assert cached("danish")["snapshot"]["record"]["title"] == "Dansk"
        assert cached("english")["snapshot"]["record"]["title"] == "Updated"
        queue("danish", "person", {"tmdb": "456"})
        local("sync")
        assert db(f"SELECT count(*) FROM metadata_snapshot WHERE entity_id='{uid}'") == "1"
        queue("japanese", "tv", {"tmdb": "2100"}, language="JA-jp")
        local("sync")
        assert cached("japanese")["snapshot"]["record"]["title"] == "作品"
        db(f"UPDATE metadata_snapshot SET revision=1, edition=NULL, etag=NULL WHERE entity_id='{uid}' AND language='ja-JP'")
        service.cli("catalog", "reset-stream")
        local("sync")
        assert cached("japanese")["snapshot"]["revision"] == a.get(url + "?language=ja-JP")["revision"]
        print("Heya · latest first read despite a skipped change, fallback replaced by translation, rebind")
        # Simulate the client staying offline past retention. A lost
        # completion cannot trigger an unbounded new round of provider jobs.
        queue("expired", "tv", {"tmdb": "7788"})
        local("sync")
        ticket = cached("expired")["request_id"]
        eventually(lambda: sql(f"SELECT outcome IS NOT NULL FROM lookup_request WHERE id='{ticket}'") == "t")
        sql(f"UPDATE lookup_request SET finished_at=now()-interval '31 days' WHERE id='{ticket}'")
    with service.run("worker"):
        eventually(lambda: sql(f"SELECT count(*) FROM lookup_request WHERE id='{ticket}'") == "0")
        local("sync")
        assert cached("expired")["error_code"] == "request_expired"
        assert local("sync")["submitted"] == 0 and stub.calls["/3/tv/7788"] == 1
        print("Heya · expired private outcomes are reconciled without a resubmission loop")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        sql = lambda s: execute(s, "metadata")
        with service.run("serve") as url:
            a, b = [Api(url, service.cli("client", "add", name).strip()) for name in ("left", "right")]
            local = None
            if BACKEND:
                execute("CREATE DATABASE heya")
                heya = Service("heya", base + "/heya", HEYA_METADATA_URL=url)
                heya.cli("migrate")
                local = lambda *args: json.loads(heya.cli("metadata", *args))
                db = lambda statement: execute(statement, "heya")
                assert (
                    local(
                        "enqueue",
                        "album artist",
                        '{"kind":"artist","ids":{"deezer":"1234"}}',
                        "--section",
                        "apple,musicbrainz",
                    )["state"]
                    == "queued"
                )
                heya.env["HEYA_METADATA_TOKEN"] = service.cli("client", "add", "heya").strip()
            private_flow(service, a, b, stub, sql, local)
            if BACKEND:
                local_flow(service, a, stub, heya, local, db, sql)
