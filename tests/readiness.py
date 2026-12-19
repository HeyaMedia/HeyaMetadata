"""Shared service release checks. All providers and database clocks are local fixtures."""

from pathlib import Path
import json
from catalog import Api, Stub, Service, postgres, eventually, mbid, sample
from flows import intent, outcome


def quota(api, service, stub, sql):
    # Admit distinct resources while no worker is running, then have two
    # workers contend for the last credit. No network request for the loser.
    service.cli("budget", "omdb", "1")
    sql(
        "UPDATE provider_gate SET interval_ms=5 WHERE provider IN ('omdb','tmdb','musicbrainz','lastfm','deezer','anidb')"
    )
    ids = []
    with service.run("worker"):
        for n in (801, 802, 803):
            stub.routes[f"/3/movie/{n}"] = {"id": n, "title": f"Movie {n}", "imdb_id": f"tt{n:07d}"}
            ids.append(api.fetch("movie", {"tmdb": str(n)}))
    paths = [f"/v1/catalog/{i}/ensure?section=ratings" for i in ids]
    stub.routes["/omdb"] = lambda q: {
        "Response": "True",
        "imdbID": q["i"][0],
        "Type": "movie",
        "Ratings": [{"Source": "Internet Movie Database", "Value": "8/10"}],
    }
    tickets = [api.post(path, code=202) for path in paths[:2]]
    with service.run("worker"), service.run("worker"):
        eventually(
            lambda: sql(
                "SELECT count(*) FROM source_record WHERE provider='omdb' AND state IN ('ready','failed')"
            )
            == "2"
        )
        states = [api.get("/v1/requests/" + t["request_id"]) for t in tickets]
        loser = next(i for i, s in enumerate(states) if s["state"] == "failed")
        assert states[loser]["error_code"] == "quota_exhausted" and states[loser]["attempts"] == 0
        assert stub.calls["/omdb"] == 1 and states[1 - loser]["state"] == "ready"
    with service.run("worker"):
        stats = next(p for p in api.get("/stats")["providers"] if p["provider"] == "omdb")
        assert (
            stats["quota_remaining"] == 0
            and stats["quota_used"] == 1
            and stats["next_credit_seconds"] > 86000
        )
        assert api.post(paths[1 - loser])["state"] == "resolved"
        assert api.post(paths[2], code=503)["code"] == "provider_paused"
        assert stub.calls["/omdb"] == 1
        sql("UPDATE provider_charge SET bucket=now()-interval '25 hours' WHERE provider='omdb'")
        api.wait(api.post(paths[loser], code=202))
        assert stub.calls["/omdb"] == 2
        service.cli("budget", "lastfm", "1")
        sql("INSERT INTO provider_charge(provider,bucket) VALUES ('lastfm',date_trunc('month',now(),'UTC'))")
        assert sql("SELECT remaining FROM provider_usage WHERE provider='lastfm'") == "0"
        sql("UPDATE provider_charge SET bucket=bucket-interval '1 month' WHERE provider='lastfm'")
        assert sql("SELECT remaining FROM provider_usage WHERE provider='lastfm'") == "1"
    print(
        "Limits · concurrent last credit, restart, cache hit, skipped cold call, rolling day and calendar month"
    )


def music(api, service, stub, sql):
    store = "https://www.deezer.com/artist/808"
    artist = {"id": mbid(41), "name": "Anchor"}

    def group(n):
        return {
            "id": mbid(10000 + n),
            "title": f"Album {n}",
            "primary-type": "Album",
            "artist-credit": [{"artist": artist}],
        }

    stub.routes["/artist/808"] = {"id": 808, "name": "Anchor"}
    stub.routes["/ws/2/artist/" + artist["id"]] = {
        **artist,
        "relations": [
            {"url": {"resource": store}},
            {"url": {"resource": "https://www.discogs.com/artist/808"}},
        ],
        "release-groups": [group(0)],
    }

    def browse(q):
        assert q["artist"] == [artist["id"]] and q["inc"] == ["artist-credits"] and q["limit"] == ["100"]
        start = int(q["offset"][0])
        return {
            "release-group-count": 116,
            "release-group-offset": start,
            "release-groups": [group(n) for n in range(start, min(116, start + 100))],
        }

    stub.routes["/ws/2/release-group"] = browse
    with service.run("worker"):
        uid = api.fetch("artist", {"deezer": "808"})
        multi = intent("artist", {"deezer": "808", "musicbrainz": artist["id"]})
        result = outcome(api, api.post("/v1/lookups", multi, 202))
        assert result["entity_id"] == uid
        path = "/v1/catalog/" + uid
        assert api.get(path)["record"]["counts"]["release_group"] == 1
        url = path + "/ensure?section=release_groups"
        api.post(url + ":100", code=400)
        api.wait(api.post(url, code=202))
        r = api.get(path)["record"]
        assert r["counts"]["release_group"] == 100 and r["metrics"]["musicbrainz.release_groups.total"] == 116
        api.wait(api.post(url + ":100", code=202))
        latest = api.get(path)
        assert latest["record"]["counts"]["release_group"] == 116 and latest["record"]["title"] == "Anchor"
        assert latest["record"]["metrics"]["musicbrainz.release_groups.through"] == 116
        assert api.post(url)["state"] == "resolved"
        api.post(url + ":200", code=400)
        assert stub.calls["/ws/2/release-group"] == 2
        # A first-page refresh must not inherit the end cursor from an
        # older, shorter response. Keep verified links while catching up.
        def grown(q):
            page = browse(q)
            page["release-group-count"] = 117
            if page["release-group-offset"] == 100:
                page["release-groups"].append(group(116))
            return page

        stub.routes["/ws/2/release-group"] = grown
        sql("UPDATE source_record SET fresh_until=now() WHERE external LIKE '%/release-groups/%'")
        api.wait(api.post(url, code=202))
        revised = api.get(path)["record"]
        assert revised["metrics"]["musicbrainz.release_groups.total"] == 117
        assert revised["metrics"]["musicbrainz.release_groups.through"] == 100
        assert revised["counts"]["release_group"] == 116
        api.wait(api.post(url + ":100", code=202))
        latest = api.get(path)
        assert latest["record"]["metrics"]["musicbrainz.release_groups.through"] == 117
        assert latest["record"]["counts"]["release_group"] == 117
        sql("UPDATE source_record SET fresh_until=now() WHERE external LIKE '%/release-groups/0100'")

        def wrong(q):
            data = browse(q)
            data["release-groups"][0]["artist-credit"][0]["artist"] = {"id": mbid(99), "name": "Anchor"}
            return data

        stub.routes["/ws/2/release-group"] = wrong
        assert api.wait(api.post(url + ":100", code=202), "failed")["error_code"] == "invalid_response"
        assert api.get(path) == latest
        assert not any(key.startswith("/ws/2/release/") for key in stub.calls)
        print(
            "Music · late verified artist ID, two explicit pages, deduplication, conflicting credit, preserved snapshot"
        )
        stub.routes["/2.0/"] = {"error": 29, "message": "too many requests"}
        last = api.post(path + "/ensure?section=lastfm", code=202)
        eventually(
            lambda: sql(
                "SELECT next_start>now()+interval '250 seconds' FROM provider_gate WHERE provider='lastfm'"
            )
            == "t"
        )
        assert stub.calls["/2.0/"] == 1
        sql(
            "UPDATE source_record SET deadline=now()-interval '1 second' WHERE provider='lastfm' AND state='queued'"
        )
        assert api.get(path) == latest
        stub.routes["/artists/808"] = (
            200,
            {"id": 808, "name": "Anchor"},
            {"X-Discogs-Ratelimit-Remaining": "0", "Retry-After": "96"},
        )
        api.wait(api.post(path + "/ensure?section=discogs", code=202))
        assert (
            sql("SELECT next_start>now()+interval '85 seconds' FROM provider_gate WHERE provider='discogs'")
            == "t"
        )
        stub.routes["/ws/2/artist/" + mbid(81)] = (503, {}, {"Retry-After": "100000"})
        failed = outcome(
            api, api.post("/v1/lookups", intent("artist", {"musicbrainz": mbid(81)}), 202), "failed"
        )
        assert failed["error_code"] == "rate_limited"
        assert (
            sql(
                "SELECT next_start>now()+interval '99000 seconds' FROM provider_gate WHERE provider='musicbrainz'"
            )
            == "t"
        )
        api.post("/v1/lookups", intent("artist", {"musicbrainz": mbid(82)}), 503)
        assert not stub.calls["/ws/2/artist/" + mbid(82)]
        print(
            "Signals · Last.fm error 29 in a 200, successful Discogs last slot, MusicBrainz 503 longer than 24h"
        )
    with service.run("worker"):
        api.wait(last, "failed")
        assert stub.calls["/2.0/"] == 1


def anime(api, service, stub, sql):
    with service.run("worker"):
        stub.routes["/3/tv/1200"] = sample("series-1200.synthetic.json")
        uid = api.fetch("anime", {"tmdb": "1200"})
        service.cli(
            "catalog", "import", uid, "anime_lists", str(Path(__file__).parent / "fixtures/cours.json")
        )
        path = "/v1/catalog/" + uid
        saved = api.get(path)
        stub.routes["/httpapi"] = b'<?xml version="1.0"?><error code="330">Anime not found</error>'
        api.wait(api.post(path + "/ensure?section=anidb:16000", code=202), "missing")
        assert sql("SELECT blocked_until IS NULL FROM provider_gate WHERE provider='anidb'") == "t"
        stub.routes["/httpapi"] = b'<error code="500">banned</error>'
        failure = api.wait(api.post(path + "/ensure?section=anidb:16001", code=202), "failed")
        assert failure["error_code"] == "anidb_banned" and failure["attempts"] == 1
        assert (
            sql("SELECT next_start>now()+interval '55 minutes' FROM provider_gate WHERE provider='anidb'")
            == "t"
        )
        assert api.get(path) == saved and stub.calls["/httpapi"] == 2
        print("AniDB · XML miss and ban are distinct, blocked provider keeps prior anime snapshot")


def retention(api, service, stub, sql):
    with service.run("worker"):
        stub.routes["/3/search/person"] = {"results": []}
        result = outcome(
            api, api.post("/v1/lookups", intent("person", query="Ephemeral", upstream=True), 202), "no_match"
        )
    head = api.get("/v1/changes")
    count = sql("SELECT count(*) FROM projection")
    sql("""UPDATE catalog_change SET published_at=now()-interval '91 days' WHERE seq<=2;
        UPDATE source_record SET deadline=now()-interval '32 days' WHERE kind='search_person';
        UPDATE receipt SET created_at=now()-interval '32 days';
        UPDATE lookup_request SET finished_at=now()-interval '32 days' WHERE kind='person'""")
    with service.run("worker"):
        eventually(lambda: sql("SELECT floor FROM stream") == "2")
        eventually(lambda: sql("SELECT count(*) FROM receipt") == "0")
        assert sql("SELECT count(*) FROM source_record WHERE kind='search_person'") == "0"
        assert sql("SELECT count(*) FROM projection") == count
        assert (
            api.get("/v1/changes?stream_id=" + head["stream_id"] + "&after=1", code=409)["code"]
            == "reset_cursor"
        )
        page = api.get("/v1/changes")
        assert page["changes"][0]["seq"] == 3 and page["head"] == head["head"]
        api.get("/v1/lookups/" + result["request_id"], code=404)
        sql("UPDATE catalog_change SET published_at=now()-interval '92 days'")
    with service.run("worker"):
        eventually(lambda: sql("SELECT head=floor FROM stream") == "t")
        page = api.get("/v1/changes")
        assert not page["changes"] and page["next"] == page["head"] == head["head"]
    print("Retention · bounded cleanup, cursor reset and initial empty page at retained head, no detail loss")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        sql = lambda s: execute(s, "metadata")
        with service.run("serve") as url:
            api = Api(url, service.cli("client", "add", "readiness").strip())
            for check in [quota, music, anime, retention]:
                check(api, service, stub, sql)
