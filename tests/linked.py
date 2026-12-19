"""One fetch for the same linked record, regardless of who opens it first."""
import json

from acceptance import BACKEND, http
from catalog import Api, Service, Stub, eventually, mbid, postgres
from flows import intent, outcome


def run(service, sql, stub, backend=None, db=None):
    service.cli("migrate")
    sql("UPDATE provider_gate SET interval_ms=10")
    token = service.cli("client", "add", "linked").strip()
    stub.routes.update({
        "/3/collection/1": {"id": 1, "name": "Films", "parts": [{"id": 21, "title": "Movie"}]},
        "/3/movie/21": {"id": 21, "title": "Movie"},
        "/ws/2/release-group/" + mbid(31): {
            "id": mbid(31), "title": "Album", "releases": [{"id": mbid(32), "title": "Edition"}],
        },
        "/ws/2/release/" + mbid(32): {
            "id": mbid(32), "title": "Edition", "media": [{"position": 1, "track-count": 1, "tracks": [
                {"id": mbid(34), "position": 1, "title": "Song", "recording": {"id": mbid(33), "title": "Song"}}
            ]}],
        },
        "/ws/2/recording/" + mbid(33): {"id": mbid(33), "title": "Song"},
    })
    for number in (41, 42):
        route = f"/3/tv/{number}"
        season = {"id": number * 10, "name": "Season", "season_number": 1, "episode_count": 1}
        episode = {"id": number * 100, "name": "Episode", "season_number": 1, "episode_number": 1}
        stub.routes[route] = {"id": number, "name": "Show", "seasons": [season]}
        stub.routes[route + "/season/1"] = {**season, "episodes": [episode]}
        stub.routes[route + "/season/1/episode/1"] = episode

    with service.run("serve") as url:
        api = Api(url, token)
        if backend:
            backend.env.update(HEYA_METADATA_URL=url, HEYA_METADATA_TOKEN=token)
            backend.cli("migrate")
            backend.cli("metadata", "sync")
        with service.run("worker"):
            collection = api.fetch("collection", {"tmdb": "1"})
            album = api.fetch("release_group", {"musicbrainz": mbid(31)})
            tv = api.fetch("tv", {"tmdb": "41"})
            anime = api.fetch("anime", {"tmdb": "42"})

        def open_children(children):
            tickets = []
            before = stub.calls.copy()
            for parent, kind, scheme, value in children:
                uid = sql(f"SELECT entity_id FROM claim WHERE kind='{kind}' AND scheme='{scheme}' AND value='{value}'")
                assert uid, (kind, value)
                path = "/v1/catalog/" + uid
                link = f"/catalog/{parent}/lookup/{uid}"
                assert api.get(link) == "unknown"
                # A passive preview never admits work. The authorized POST, API,
                # CLI and both lookup protocols share the same provider job.
                headers = {"Origin": url, "X-Heya-Local": "lookup"}
                http(url + f"/catalog/{uid}?from={parent}", headers={"User-Agent": "Googlebot"})
                assert api.get(link) == "unknown"
                if kind == "movie":
                    sql("UPDATE provider_gate SET paused=true WHERE provider='tmdb'")
                    assert api.get(path, code=503)["code"] == "provider_paused"
                    assert api.send(link, {}, headers=headers)[0] == "paused"
                    sql("UPDATE provider_gate SET paused=false WHERE provider='tmdb'")
                assert api.send(link, {}, headers=headers)[0] == "pending"
                cli = json.loads(service.cli("catalog", "get", uid))
                assert cli["state"] == "pending"
                direct = api.get(path, code=202)
                if backend:
                    opened = json.loads(backend.cli("metadata", "get", uid))
                    assert opened.pop("retry_after") >= 1 and opened == direct
                    if kind == "movie":
                        db(f"""INSERT INTO metadata_snapshot(entity_id,language,revision,etag)
                            VALUES ('{uid}','en-US',1,'"previous"')""")
                        backend.cli("metadata", "sync")
                        assert db(f"""SELECT wanted AND due>now() AND revision=1 AND etag='"previous"'
                            AND attempts=0 AND error_code IS NULL FROM metadata_snapshot
                            WHERE entity_id='{uid}'""") == "t"
                assert direct == api.post(path + "/ensure", code=202)
                evidence = {scheme: value}
                assert direct == api.post("/v1/discoveries", {"kind": kind, "ids": evidence}, 202)
                durable = api.post("/v1/lookups", intent(kind, evidence), 202)
                assert api.get(link) == "pending"
                assert sql(f"SELECT count(*) FROM source_record WHERE kind='{kind}' AND external='{value}'") == "1"
                tickets.append((uid, link, direct, durable))
            assert stub.calls == before
            with service.run("worker"):
                for uid, link, direct, durable in tickets:
                    assert api.wait(direct)["entity_id"] == uid
                    assert outcome(api, durable)["entity_id"] == uid
                    eventually(lambda: api.get(link) == "ready")
                    assert json.loads(service.cli("catalog", "get", uid)) == api.get("/v1/catalog/" + uid)
            assert sum((stub.calls - before).values()) == len(children), stub.calls
            return [ticket[0] for ticket in tickets]

        _, edition, season, anime_season = open_children([
            (collection, "movie", "tmdb", "21"),
            (album, "release", "musicbrainz", mbid(32)),
            (tv, "season", "tmdb_order", "41/1"),
            (anime, "anime_season", "tmdb_order", "42/1"),
        ])
        open_children([
            (edition, "recording", "musicbrainz", mbid(33)),
            (season, "episode", "tmdb_order", "41/1/1"),
            (anime_season, "anime_episode", "tmdb_order", "42/1/1"),
        ])
        # Duplicate cast, crew and collection mentions must produce one
        # clickable entry before a profile exists, then one saved entry.
        for number in (75, 76):
            stub.routes[f"/3/movie/{number}"] = {
                "id": number, "title": f"Part {number}",
                "belongs_to_collection": {"id": 150, "name": "Fixture Collection", "poster_path": "/box.jpg"},
                "credits": {
                    "cast": [{"id": 12, "name": "Dr. Example", "profile_path": "/portrait.jpg"}],
                    "crew": [{"id": 12, "name": "Dr. Example", "job": "Writer"},
                             {"id": 13, "name": "Crew Only", "job": "Director"}],
                },
            }
        stub.routes["/3/collection/150"] = {"id": 150, "name": "Fixture Collection", "parts": []}
        stub.routes["/3/person/12"] = {"id": 12, "name": "Dr. Example", "profile_path": "/portrait.jpg"}
        with service.run("worker"):
            parent = api.fetch("movie", {"tmdb": "75"})
            api.fetch("movie", {"tmdb": "76"})

        def directory(query):
            return http(url + "/catalog?" + query)[0].decode()

        before = stub.calls.copy()
        person = sql("SELECT entity_id FROM claim WHERE kind='person' AND scheme='tmdb' AND value='12'")
        box = sql("SELECT entity_id FROM claim WHERE kind='collection' AND scheme='tmdb' AND value='150'")
        assert directory("group=people").count(f'class="tile" href="/catalog/{person}"') == 1
        assert directory("group=collections").count(f'class="tile" href="/catalog/{box}"') == 1
        assert "Crew Only" in directory("group=people") and "Crew Only" not in directory("q=crew+only")
        assert "Dr. Example" in directory("q=dr+example")
        assert "Fixture Collection" in directory("group=collections&q=fixture")
        assert api.get("/catalog/suggest?q=dr+example")["results"][0]["href"] == "/catalog/" + person
        assert stub.calls == before
        open_children([(parent, "person", "tmdb", "12"), (parent, "collection", "tmdb", "150")])
        assert directory("group=people").count(f'class="tile" href="/catalog/{person}"') == 1
        assert directory("group=collections").count(f'class="tile" href="/catalog/{box}"') == 1
        assert stub.calls["/3/person/12"] == stub.calls["/3/collection/150"] == 1
        assert not stub.calls["/3/person/13"]
        assert sql("SELECT count(*) FROM lookup_extra") == "0"
    print("Linked records · shared requests across browser, API, CLI and durable lookups")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, sql), stub.serve() as origin:
        sql("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        backend = None
        if BACKEND:
            sql("CREATE DATABASE heya")
            backend = Service("heya", base + "/heya")
        run(service, lambda q: sql(q, "metadata"), stub, backend, lambda q: sql(q, "heya"))
