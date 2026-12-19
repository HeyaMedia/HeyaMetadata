"""Portable acceptance tests. Only the local HTTP stub and tmpfs PostgreSQL are used."""

import contextlib
import json
import tempfile
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib import error, request
from urllib.parse import parse_qs, urlparse

from acceptance import BACKEND, Service, eventually, postgres


def sample(name):
    return json.loads((Path(__file__).parent / "fixtures" / name).read_bytes())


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


def baseline(cli, sql):
    cli("migrate")
    assert sql("SELECT service FROM service_identity") == "heya-metadata"
    assert sql("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version") == "1\n2\n3\n4"
    assert sql("SELECT count(*) FROM task_schedule WHERE next_run IS NOT NULL") == "1"
    assert sql("SELECT count(*) FROM archive_pending") == "0"
    assert sql("SELECT relpersistence FROM pg_class WHERE oid='deezer_preview'::regclass") == "u"
    assert sql("SELECT to_regclass('projection_search') IS NOT NULL") == "t"
    assert sql("SELECT titles FROM anidb_title_sync") == "0"
    assert sql("SELECT count(*) FROM provider_gate") == "24"
    assert sql("SELECT interval_ms,slots FROM provider_gate WHERE provider='tmdb'") == "500|2"
    assert sql("SELECT count(*) FROM projection") == "0"
    assert sql("SELECT head FROM stream") == "0"
    assert sql("SELECT count(*) FROM river_job") == "0"
    assert sql("SELECT count(*) FROM discography_decision") == "0"
    assert sql("SELECT relpersistence FROM pg_class WHERE oid='fingerprint_input'::regclass") == "u"
    stream = sql("SELECT id FROM stream")
    cli("migrate")
    assert sql("SELECT id FROM stream") == stream
    assert sql("SELECT count(*) FROM provider_gate") == "24"
    print("Baseline · 0001, lookup indexes, empty stream, provider gates and idempotent migrations")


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


def movies(api, stub, sql, cli):
    film = sample("matrix.source.json")
    film.update(
        vote_average=8.2, vote_count=1024, overview="A synthetic overview", poster_path="/primary.jpg"
    )
    stub.routes["/3/movie/603"] = lambda params: (
        {**film, "overview": "Dansk tekst"} if params["language"] == ["da-DK"] else film
    )
    ratings = {
        "Response": "True",
        "imdbID": "tt0133093",
        "Type": "movie",
        "imdbVotes": "1,234",
        "Ratings": [
            {"Source": "Internet Movie Database", "Value": "8.7/10"},
            {"Source": "Rotten Tomatoes", "Value": "83%"},
        ],
    }
    stub.routes["/omdb"] = ratings
    ids = {"tmdb": "603", "imdb": "tt0133093"}
    mid = api.fetch("movie", ids)
    url = "/v1/catalog/" + mid
    assert api.post("/v1/discoveries", {"kind": "movie", "ids": {"imdb": "tt0133093"}})["entity_id"] == mid
    assert (
        api.post("/v1/discoveries", {"kind": "movie", "ids": {"tmdb": "603", "imdb": "tt0078748"}})["state"]
        == "needs_selection"
    )
    assert api.get(url)["revision"] == 1
    assert api.get("/v1/movies/tmdb/603")["movie"]["title"] == "The Matrix"
    api.wait(api.post(url + "/ensure?section=ratings", code=202))
    detail, headers = api.send(url)
    assert detail["revision"] == 2
    rec = detail["record"]
    assert rec["detail"]["kind"] == "movie" and rec["date"] == "1999-03-31"
    film_detail = rec["detail"]["data"]
    assert film_detail["budget"] == 63000000 and film_detail["revenue"] == 463517383
    assert (
        film_detail["runtime"] == 136
        and film_detail["status"] == "Released"
        and film_detail["animation"] is False
    )
    assert film_detail["languages"] == ["en"] and "US" in film_detail["countries"]
    assert any(r["certification"] == "14A" for r in film_detail["releases"])
    assert "Action" in rec["genres"] and "Matrix" in rec["aliases"]
    assert all(len(art["id"]) == 64 and art["source"] == "tmdb" for art in rec["artwork"])
    assert rec["counts"]["studio"] >= 1 and rec["counts"]["crew"] == rec["counts"]["collection"] == 1
    assert detail["record"]["counts"]["cast"] == 2
    assert {r["system"]: r["scale"] for r in detail["record"]["ratings"]} == {
        "TMDB": 10,
        "Internet Movie Database": 10,
        "Rotten Tomatoes": 100,
    }
    assert detail["record"]["evidence"]["title"]["source"] == "tmdb"
    assert api.get("/v1/search?q=matrix")[0]["id"] == mid
    assert json.loads(cli("catalog", "get", mid)) == detail
    assert json.loads(cli("catalog", "explain", mid)) == api.get(url + "/sources")
    api.wait(api.post(url + "/ensure?language=da-DK", code=202))
    da = api.get(url + "?language=da-DK")
    assert da["record"]["overview"] == "Dansk tekst" and da["record"]["id"] == mid
    assert da["record"]["ratings"] == detail["record"]["ratings"]
    # A new language changes the advertised choices even on the English
    # edition. Only its revision and language inventory should change.
    expanded, newer_headers = api.send(url, headers={"If-None-Match": headers["ETag"]})
    assert expanded["record"] == detail["record"]
    assert expanded["revision"] == detail["revision"] + 1
    assert set(expanded["available_languages"]) - set(detail["available_languages"]) == {"da-DK"}
    assert api.post(url + "/ensure?language=da-DK&section=ratings")["state"] == "resolved"
    assert stub.calls["/omdb"] == 1
    # Expire only the optional source using database time.
    sql("UPDATE source_record SET fresh_until=now()-interval '1 day' WHERE provider='omdb'")
    stub.routes["/omdb"] = {**ratings, "imdbID": "tt0000000"}
    failed = api.wait(api.post(url + "/ensure?section=ratings", code=202), "failed")
    assert failed["error_code"] == "invalid_response"
    assert api.get(url + "/sources")["sources"][0]["state"] == "failed"
    assert api.post(url + "/ensure?section=ratings", code=409)["code"] == "operator_retry_required"
    stub.routes["/omdb"] = ratings
    ratings["Ratings"].reverse()
    cli("catalog", "retry", mid, "--section", "ratings")
    eventually(lambda: api.get(url + "/sources")["sources"][0]["state"] == "ready")
    stable = api.get(url)
    cli("catalog", "rebuild", mid)
    assert stable == api.get(url)
    assert api.send(url, code=304, headers={"If-None-Match": newer_headers["ETag"]})[0] is None
    ratings["Ratings"][0]["Value"] = "97%"
    sql("UPDATE source_record SET fresh_until=now()-interval '1 day' WHERE provider='omdb'")
    api.wait(api.post(url + "/ensure?section=ratings", code=202))
    assert api.get(url)["revision"] == stable["revision"] + 1
    assert stub.calls == {"/3/movie/603": 2, "/omdb": 4}, stub.calls
    print(
        "Movie · coalesced IDs, separate sources, no fan-out, partial recovery, stable rebuild, two languages"
    )
    return mid


def relationships(api, stub, sql, cli, mid):
    path = "/v1/catalog/" + mid
    first = api.get(path + "/links?relation=cast&limit=1")
    assert first["next"] == 1 and first["links"][0]["character"] == "Neo"
    second = api.get(path + "/links?relation=cast&limit=1&offset=1")
    assert second["next"] is None and second["links"][0]["title"] == "Laurence Fishburne"
    assert first == json.loads(cli("catalog", "links", mid, "--relation", "cast", "--limit", "1"))
    existing = first["links"][0]["entity_id"]
    assert existing and not stub.calls["/3/person/6384"]
    stub.routes["/3/person/6384"] = {
        "id": 6384,
        "name": "Keanu Reeves",
        "imdb_id": "nm0000206",
        "combined_credits": {
            "cast": [{"id": 603, "media_type": "movie", "title": "The Matrix", "character": "Neo"}]
        },
    }
    assert api.fetch("person", {"tmdb": "6384"}) == existing
    assert api.get("/v1/catalog/" + existing + "/links")["links"][0]["entity_id"] == mid
    stub.routes["/3/person/3036"] = sample("person-3036.synthetic.json")
    person = api.fetch("person", {"tmdb": "3036"})
    detail = api.get("/v1/catalog/" + person)["record"]
    assert detail["ids"]["imdb"] == "nm9999999" and detail["overview"].startswith("Synthetic biography")
    assert detail["date"] == "1966-06" and detail["detail"]["data"]["popularity"] == 0
    assert detail["aliases"] == ["Synthetic Alias"] and len(detail["artwork"]) == 2
    cli(
        "catalog",
        "correct",
        "reject",
        person,
        "--target",
        existing,
        "--actor",
        "fixture",
        "--reason",
        "different people",
    )
    cli(
        "catalog",
        "correct",
        "merge",
        person,
        "--target",
        existing,
        "--actor",
        "fixture",
        "--reason",
        "collision",
        success=False,
    )
    assert sql("SELECT count(*) FROM identity_decision") == "1"
    stub.routes["/3/search/movie"] = sample("matrix.search.source.json")
    query = {"kind": "movie", "query": "The Matrix", "upstream": True}
    api.wait(api.post("/v1/discoveries", query, 202))
    choices = api.post("/v1/discoveries", query)
    assert choices["state"] == "needs_selection" and len(choices["candidates"]) == 3
    token = {"candidate": choices["candidates"][0]["candidate"]}
    other = Api(api.base, cli("client", "add", "candidate-check").strip())
    other.post("/v1/resolutions", token, 404)
    assert api.post("/v1/resolutions", token)["entity_id"] == mid
    sql("UPDATE candidate SET expires=now()-interval '1 second'")
    api.post("/v1/resolutions", token, 404)
    stub.routes["/3/collection/2344"] = {
        "id": 2344,
        "name": "The Matrix Collection",
        "parts": [{"id": 603, "title": "The Matrix"}, {"id": 604, "title": "Another film"}],
    }
    collection = api.fetch("collection", {"tmdb": "2344"})
    members = api.get("/v1/catalog/" + collection + "/links?relation=member&limit=1")
    assert members["next"] == 1 and members["links"][0]["entity_id"] == mid and not stub.calls["/3/movie/604"]
    assert stub.calls["/3/movie/603"] == 2
    print(
        "Discovery · private expiring selection, paged links, lazy identities, filmography, rejected collision"
    )


def episodic(api, stub, sql, cli):
    series = sample("series-1200.synthetic.json")

    def localized(params):
        return (
            {**series, "name": "Eksempelekspedition", "overview": "En fiktiv ekspedition."}
            if params["language"] == ["da-DK"]
            else series
        )

    series["videos"] = {"results": [{"site": "YouTube", "key": "synthetic01", "type": "Trailer"}]}
    series["images"]["logos"] = [{"file_path": "/show-logo.png", "iso_639_1": "en"}]
    stub.routes.update(
        {
            "/3/tv/1200": localized,
            "/3/tv/1200/season/0": sample("season-12000.synthetic.json"),
            "/3/tv/1200/season/0/episode/1": sample("episode-120001.synthetic.json"),
        }
    )
    stub.routes["/3/tv/1200/season/0"]["poster_path"] = "/season.jpg"
    stub.routes["/3/tv/1200/season/0/episode/1"]["still_path"] = "/still.jpg"
    show = api.fetch("tv", {"tmdb": "1200"})
    path = "/v1/catalog/" + show
    record = api.get(path)["record"]
    assert record["ids"]["tvdb"] == "9007199254740993"
    assert record["detail"]["data"]["episodes"] == 0 and record["date"] == "2020-03"
    assert record["detail"]["data"]["certifications"]["US"] == "TV-PG"
    assert record["counts"]["cast"] == 2
    assert record["counts"]["crew"] == record["counts"]["video"] == 1
    assert record["counts"]["recommendation"] >= 1 and record["artwork"]
    assert "Animation" in record["genres"] and record["detail"]["data"]["status"] == "Returning Series"
    assert record["detail"]["data"]["homepage"] == "https://example.invalid/expedition"
    assert "Eksempelekspedition" in record["aliases"]
    assert api.get(path + "/links?relation=crew")["links"][0]["role"] == "Writer"
    api.wait(api.post(path + "/ensure?language=da-DK", code=202))
    danish = api.get(path + "?language=da-DK")["record"]
    assert danish["title"] == "Eksempelekspedition" and danish["overview"] == "En fiktiv ekspedition."
    assert record["counts"]["network"] == record["counts"]["studio"] == record["counts"]["creator"] == 1
    assert not stub.calls["/3/tv/1200/season/0"]
    season = api.fetch("season", {"tmdb_order": "1200/0"})
    assert api.get(path + "/links?relation=season")["links"][0]["entity_id"] == season
    season_record = api.get("/v1/catalog/" + season)["record"]
    assert season_record["date"] == "2020" and season_record["detail"]["data"]["episode_count"] == 1
    assert season_record["artwork"][0]["path"] == "/season.jpg"
    assert not stub.calls["/3/tv/1200/season/0/episode/1"]
    episode = api.fetch("episode", {"tmdb_order": "1200/0/1"})
    assert api.get("/v1/catalog/" + season + "/links?relation=episode")["links"][0]["entity_id"] == episode
    ep = api.get("/v1/catalog/" + episode)["record"]
    assert ep["artwork"][0]["path"] == "/still.jpg" and ep["overview"].startswith("An independently")
    assert ep["date"] == "2020-03" and ep["detail"]["data"]["season"] == 0
    assert ep["detail"]["data"]["runtime"] == 0 and ep["ratings"][0]["value"] == 0
    assert ep["counts"]["guest_stars"] == 1
    api.post("/v1/discoveries", {"kind": "episode", "ids": {"tmdb_order": "1200/0/0"}}, 400)
    stub.routes["/shows/17"] = {
        "id": 17,
        "name": "Expedition",
        "externals": {"imdb": "tt9991200"},
        "rating": {"average": 7.5},
        "_embedded": {"cast": [{"person": {"name": "Actor", "id": 76}}]},
    }
    assert api.fetch("tv", {"tvmaze": "17"}) == show
    assert len(api.get(path)["record"]["ratings"]) == 2
    assert {s["observed_title"] for s in api.get(path + "/sources")["sources"]} == {
        "Example Expedition",
        "Expedition",
    }
    assert stub.calls["/3/tv/1200"] == 2
    anime = api.fetch("anime", {"tmdb": "1200"})
    assert anime != show and api.get("/v1/catalog/" + anime)["record"]["detail"]["kind"] == "anime"
    for ids, title in [((1978, 2004), "Battlestar Galactica"), ((1963, 2005), "Doctor Who")]:
        for y in ids:
            stub.routes[f"/3/tv/{y}"] = {
                "id": y,
                "name": title,
                "first_air_date": str(y),
                "credits": {"cast": [{"id": y + 50000, "name": f"Lead {y}"}]},
            }
            api.fetch("tv", {"tmdb": str(y)})
        assert len(api.post("/v1/discoveries", {"kind": "tv", "query": title})["candidates"]) == 2
        assert api.post("/v1/discoveries", {"kind": "tv", "query": title, "year": ids[1]})["candidates"][0][
            "date"
        ] == str(ids[1])
        ranked = api.post(
            "/v1/discoveries", {"kind": "tv", "query": title, "hints": {"cast": f"Lead {ids[1]}"}}
        )
        assert ranked["state"] == "needs_selection" and ranked["candidates"][0]["date"] == str(ids[1])
    print(
        "TV · independent children, season zero, duplicate roles, language, credits, crosswalk and namesakes"
    )
    return anime


def anime_orders(api, stub, sql, cli, anime):
    path = "/v1/catalog/" + anime
    seed = Path(__file__).parent / "fixtures/cours.json"
    cli("catalog", "import", anime, "anime_lists", str(seed))
    page = api.get(path + "/links?relation=cour")
    assert len(page["links"]) == 2 and page["links"][1]["external_ids"]["anilist"] == "12001"
    assert "anidb" not in api.get(path)["record"]["ids"]
    stub.routes["/map/all"] = {
        "result": "success",
        "data": [
            {"anidb": {"season": 1, "episode": 11, "absolute": 11}, "tvdb": {"season": 1, "episode": 11}},
            {"anidb": {"season": 2, "episode": 1, "absolute": 12}, "tvdb": {"season": 1, "episode": 12}},
            {"anidb": {"season": 2, "episode": 2, "absolute": 13}, "tvdb": {"season": 1, "episode": 13}},
        ],
    }
    api.wait(api.post(path + "/ensure?section=numbering", code=202))
    updated = api.get(path + "/links?relation=cour")
    assert updated["links"][0] == page["links"][0]
    second = updated["links"][1]
    assert second["entity_id"] == page["links"][1]["entity_id"]
    assert {"scheme": "anidb", "season": 2, "episode": "1", "absolute": "12"} in second["placements"]
    cli("catalog", "import", anime, "anime_lists", str(seed))
    assert updated == api.get(path + "/links?relation=cour") and stub.calls["/map/all"] == 1
    import gzip
    with tempfile.TemporaryDirectory() as folder:
        title_file = Path(folder) / "titles.xml.gz"
        fixture = """<animetitles><anime aid="16000"><title type="main" xml:lang="en">Expedition</title>
        <title type="official" xml:lang="ja">探検</title></anime>
        <anime aid="16004"><title type="main" xml:lang="ja">探検</title></anime></animetitles>"""
        title_file.write_bytes(gzip.compress(fixture.encode()))
        command = ("catalog","sync-anime-titles","--file",str(title_file))
        assert json.loads(cli(*command)) == {"changed": True, "titles": 3}
        title_file.write_text("<animetitles><anime>")
        cli(*command,success=False)
        choices = json.loads(cli("catalog","anime-titles","探検"))
        assert choices == api.get("/v1/anime/titles?q=%E6%8E%A2%E6%A4%9C")
        assert [x["series"] for x in choices] == [[anime],[]]
        assert api.get("/v1/search?kind=anime&q=%E6%8E%A2%E6%A4%9C")[0]["id"]==anime
        sql("UPDATE anidb_title_sync SET attempted_at=now()")
        assert json.loads(cli("catalog","sync-anime-titles")) == {"changed":False,"titles":3}
    print("Anime · scoped aliases, absolute numbering and split cour preserved through replay")


def mbid(n):
    return f"00000000-0000-4000-8000-{n:012}"


def music(api, stub, sql, cli):
    def item(kind, n, **fields):
        stub.routes[f"/ws/2/{kind.replace('_', '-')}/{mbid(n)}"] = {"id": mbid(n), **fields}

    def fetch(kind, n):
        return api.fetch(kind, {"musicbrainz": mbid(n)})

    sql("UPDATE provider_gate SET interval_ms=15 WHERE provider='musicbrainz'")
    artist = {"id": mbid(1), "name": "Ado"}
    credits = [
        {"name": "Ado", "artist": artist, "joinphrase": " feat. "},
        {"artist": {"id": mbid(2), "name": "A & B"}, "joinphrase": ""},
    ]
    recording = {"id": mbid(7), "title": "One recording", "length": 222000, "artist-credit": credits}
    item(
        "artist",
        1,
        name="Ado",
        type="Person",
        gender="Female",
        country="JP",
        area={"name": "Japan"},
        aliases=[{"locale": "ja", "primary": True, "name": "アド"}],
        annotation="Synthetic biography",
        relations=[
            {"type": "member of band", "artist": {"id": mbid(2), "name": "A & B"}},
            {"url": {"resource": "https://music.apple.com/jp/artist/ado/5678"}},
            {"url": {"resource": "https://www.discogs.com/artist/8765-Ado"}},
            {"url": {"resource": "https://www.deezer.com/artist/2345"}},
        ],
        **{
            "life-span": {"begin": "2002", "ended": False},
            "sort-name": "Ado",
            "release-groups": [{"id": mbid(3), "title": "Fixture"}],
        },
    )
    item(
        "release_group",
        3,
        title="Fixture",
        rating={"value": 4, "votes-count": 57},
        **{"primary-type": "Album", "secondary-types": ["Compilation"], "artist-credit": credits},
    )
    for n in (4, 5):
        media = [
            {
                "position": d,
                "track-count": 17,
                "title": f"Disc {d}",
                "format": "CD",
                "tracks": [{"id": mbid(n * 100 + d), "position": 1, "number": "1", "recording": recording}],
            }
            for d in (1, 2, 3)
        ]
        item(
            "release",
            n,
            title="Beloved Antichrist" + (" (remaster)" if n == 5 else ""),
            barcode="727361383305",
            country="XE",
            date="2018-02-09",
            media=media,
            **{
                "release-group": {"id": mbid(3), "title": "Fixture"},
                "label-info": [
                    {"catalog-number": "27361 38330", "label": {"id": mbid(10), "name": "Nuclear Blast"}}
                ],
            },
        )
    item(
        "recording",
        7,
        title="One recording",
        length=222000,
        isrcs=["SYNTH001"],
        releases=[{"id": mbid(4), "title": "Beloved Antichrist"}],
        **{
            "artist-credit": credits,
            "relations": [{"type": "performance", "work": {"id": mbid(8), "title": "Symphony No. 5"}}],
        },
    )
    item(
        "work",
        8,
        title="Symphony No. 5",
        type="Symphony",
        iswcs=["T-111"],
        relations=[{"type": "parts", "work": {"id": mbid(9), "title": "First movement"}}],
    )
    stub.routes[f"/release/{mbid(4)}/"] = {
        "release": "https://musicbrainz.org/release/" + mbid(4),
        "images": [{"front": True, "image": "https://coverartarchive.org/release/" + mbid(4) + "/1.jpg"}],
    }
    before = sum(stub.calls.values())
    artist_id = fetch("artist", 1)
    assert sum(stub.calls.values()) == before + 1
    a = api.get("/v1/catalog/" + artist_id)["record"]
    assert a["ids"]["deezer"] == "2345" and a["detail"]["data"]["country"] == "JP"
    assert a["date"] == "2002" and a["counts"]["release_group"] == 1 and "アド" in a["aliases"]
    assert a["overview"] == "Synthetic biography"
    assert a["detail"]["data"]["category"] == "Person" and a["detail"]["data"]["gender"] == "Female"
    assert a["detail"]["data"]["area"] == "Japan" and a["detail"]["data"]["ended"] is False
    assert a["counts"]["url"] == 3 and a["counts"]["artist"] == 1
    assert (
        api.get("/v1/catalog/" + artist_id + "/links?relation=artist")["links"][0]["role"] == "member of band"
    )
    album = fetch("release_group", 3)
    assert api.get("/v1/catalog/" + album)["record"]["ratings"][0]["scale"] == 5
    edition, remaster = fetch("release", 4), fetch("release", 5)
    assert len({edition, remaster, album}) == 3
    links = api.get("/v1/catalog/" + edition + "/links?relation=track")["links"]
    assert [r["medium"] for r in links] == [1, 2, 3]
    assert len({r["external_ids"]["track"] for r in links}) == 3
    assert links[0]["credits"][0]["join_phrase"] == " feat. " and links[0]["credits"][1]["name"] == "A & B"
    assert not stub.calls["/ws/2/recording/" + mbid(7)]
    track = fetch("recording", 7)
    assert all(r["entity_id"] == track for r in links)
    assert api.get("/v1/catalog/" + remaster + "/links?relation=track")["links"][0]["entity_id"] == track
    work = fetch("work", 8)
    assert api.get("/v1/catalog/" + track + "/links?relation=work")["links"][0]["entity_id"] == work
    assert api.get("/v1/catalog/" + work)["record"]["detail"]["kind"] == "work"
    api.wait(api.post("/v1/catalog/" + edition + "/ensure?section=artwork", code=202))
    assert api.get("/v1/catalog/" + edition)["record"]["artwork"][0]["category"] == "front"
    assert stub.calls["/ws/2/release/" + mbid(4)] == 1
    print(
        "Music · multilingual artist, album vs releases, three discs, duplicate barcode, shared recording and work"
    )
    return artist_id, track


def extras(api, stub, sql, cli, artist, track):
    path = "/v1/catalog/" + artist
    stub.routes.update(
        {
            "/artist/2345": {
                "id": 2345,
                "name": "Ado",
                "picture_xl": "https://example.test/artist.jpg",
                "nb_fan": 5700,
            },
            "/artist/2345/albums": {
                "data": [
                    {
                        "id": 909,
                        "title": "Digital edition",
                        "release_date": "2026-03-01",
                        "artist": {"id": 2345},
                    }
                ]
            },
            "/album/909": {
                "id": 909,
                "title": "Digital edition",
                "upc": "0123456",
                "tracks": {"data": [{"id": 101, "title": "Unlinked recording", "duration": 222}]},
            },
            "/artist/2345/top": {"data": [{"id": 101, "title": "Unlinked recording", "duration": 222}]},
            "/artist/2345/related": {"data": [{"id": 87, "name": "Unrelated artist"}]},
            "/lookup": {
                "results": [
                    {"wrapperType": "artist", "artistId": 5678, "artistName": "Ado"},
                    {
                        "wrapperType": "collection",
                        "artistId": 5678,
                        "collectionId": 900,
                        "collectionName": "Digital edition (All Video Version)",
                        "releaseDate": "2026-03-02T00:00:00Z",
                        "artworkUrl100": "https://is1-ssl.mzstatic.com/image/100x100bb.jpg",
                    },
                ]
            },
            "/artists/8765": {"id": 8765, "name": "Ado", "namevariations": ["An alias"]},
            "/2.0/": {
                "artist": {
                    "mbid": mbid(1),
                    "stats": {"listeners": "10394"},
                    "tags": {"tag": [{"name": "pop"}]},
                }
            },
        }
    )
    for name in ("deezer", "discography", "top_tracks", "similar", "apple", "discogs", "lastfm"):
        api.wait(api.post(path + "/ensure?section=" + name, code=202))
    result = api.get(path)
    assert result["record"]["artwork"][0]["source"] == "deezer" and "pop" in result["record"]["genres"]
    assert result["record"]["metrics"] == {"lastfm.listeners": 10394, "deezer.fans": 5700}
    assert result["record"]["counts"]["top_track"] == result["record"]["counts"]["similar"] == 1
    assert result["record"]["detail"]["data"]["country"] == "JP" and "An alias" in result["record"]["aliases"]
    stores = api.get(path + "/links?relation=store_release")["links"]
    assert len(stores) == 2 and len({l["entity_id"] for l in stores}) == 2
    assert stub.calls["/album/909"] == 0 and stub.calls["/track/101"] == 0
    edition = api.fetch("release", {"deezer": "909"})
    assert edition == next(l["entity_id"] for l in stores if l["source"] == "deezer")
    assert api.get("/v1/catalog/" + edition)["record"]["counts"]["store_track"] == 1
    sql("UPDATE source_record SET fresh_until=now() WHERE provider='deezer' AND external='2345'")
    stub.routes["/artist/2345"] = {"id": 123, "name": "Wrong"}
    api.wait(api.post(path + "/ensure?section=deezer", code=202), "failed")
    assert api.get(path) == result and stub.calls["/ws/2/artist/" + mbid(1)] == 1

    def lyrics(q):
        assert q["artist_name"] == ["Ado feat. A & B"] and q["duration"] == ["222"]
        return {
            "id": 601,
            "albumName": "Beloved Antichrist",
            "trackName": "One recording",
            "artistName": "Ado feat. A & B",
            "instrumental": False,
            "duration": 222,
            "plainLyrics": "Sample placeholder",
            "syncedLyrics": "[00:00]Sample placeholder",
        }

    stub.routes["/api/get"] = lyrics
    song = "/v1/catalog/" + track
    api.wait(api.post(song + "/ensure?section=lyrics", code=202))
    item = api.get(song)["record"]["lyrics"]
    assert (
        item["id"] == "601"
        and len(item["synced_sha256"]) == 64
        and item["plain_sha256"] != item["synced_sha256"]
    )
    assert "placeholder" not in sql("SELECT document FROM source_record WHERE provider='lrclib'")
    print(
        "Optional music · gated storefronts, shared release stub, isolated provider failure and lyric evidence"
    )


def orders(api, stub, sql, cli):
    rows = sample("oneals.json")
    stub.routes["/3/tv/62856"] = {
        "id": 62856,
        "name": "The Real O'Neals",
        "first_air_date": "2016-03-02",
        "number_of_episodes": 29,
        "number_of_seasons": 3,
        "episode_run_time": [23],
        "external_ids": {"tvdb_id": 295519, "imdb_id": "tt4422756"},
    }
    show = api.fetch("tv", {"tmdb": "62856"})
    path = "/v1/catalog/" + show
    seed = Path(__file__).parent / "fixtures/oneals.json"
    cli("catalog", "import", show, "orders", str(seed))
    page = api.get(path + "/links?relation=placement")
    assert len(page["links"]) == 3 and sum(len(r["placements"]) for r in page["links"]) == 19
    assert len({p["scheme"] for r in page["links"] for p in r["placements"]}) == 7
    absolute = api.get(path + "/links?order=tvdb.absolute&number=8")
    aired = api.get(path + "/links?order=tmdb.aired&season=1&number=8")
    assert absolute == aired and len(absolute["links"]) == 1
    assert aired == json.loads(
        cli("catalog", "links", show, "--order", "tmdb.aired", "--season", "1", "--number", "8")
    )
    row = next(r for r in rows["episodes"] if r["ids"]["tmdb"] == "1177520")
    stub.routes["/3/tv/62856/season/1/episode/8"] = {
        "show_id": 62856,
        "season_number": 1,
        "episode_number": 8,
        "id": 1177520,
        "name": row["title"],
        "air_date": row["date"],
        "external_ids": {"tvdb_id": 5450807},
    }
    episode = api.fetch("episode", {"tmdb_order": "62856/1/8"})
    assert episode == absolute["links"][0]["entity_id"]
    assert api.get("/v1/catalog/" + episode)["record"]["title"] == "The Real Book Club"
    cli("catalog", "import", show, "orders", str(seed))
    assert page == api.get(path + "/links?relation=placement")
    # Same-day episodes and DVD ordering are explicit, even when two positions coincide.
    stub.routes["/v4/series/295519/extended"] = {
        "data": {
            "id": 295519,
            "name": "The Real O'Neals",
            "remoteIds": [{"id": "62856", "sourceName": "TheMovieDB.com"}],
            "episodes": [
                {"id": 1010 + n, "seasonNumber": 1, "number": n, "aired": "2016-03-02", "absoluteNumber": n}
                for n in (1, 2)
            ],
        }
    }
    api.wait(api.post(path + "/ensure?section=tvdb", code=202))
    same_day = [r for r in api.get(path + "/links?order=tvdb&season=1")["links"] if r["date"] == "2016-03-02"]
    assert len({r["entity_id"] for r in same_day}) == 2
    # Independently reserved TVDB and TMDB placeholders can converge only
    # after the detail provider confirms the crosswalk. A rejection blocks it.
    stub.routes["/3/tv/62856/season/1"] = {
        "id": 77777, "name": "Season 1", "season_number": 1,
        "episodes": [{"episode_number": n, "season_number": 1, "name": f"Part {n}"} for n in (1, 2)],
    }
    season = api.fetch("season", {"tmdb_order": "62856/1"})
    links = api.get("/v1/catalog/" + season + "/links?relation=episode")["links"]
    for n in (1, 2):
        stub.routes[f"/3/tv/62856/season/1/episode/{n}"] = {
            "id": 88000 + n, "name": f"Part {n}", "season_number": 1, "episode_number": n,
            "external_ids": {"tvdb_id": 1010 + n},
        }
        anchor = links[n - 1]["entity_id"]
        other = sql(f"SELECT entity_id FROM claim WHERE kind='episode' AND scheme='tvdb' AND value='{1010+n}'")
        assert other and other != anchor
        if n == 1:
            assert api.fetch("episode", {"tmdb_order": "62856/1/1"}) == anchor
            assert sql(f"SELECT redirect FROM entity WHERE id='{other}'") == anchor
            assert anchor in {r["entity_id"] for r in api.get(path + "/links?order=tvdb")["links"]}
        else:
            cli("catalog", "correct", "reject", other, "--target", anchor, "--actor", "fixture", "--reason", "disputed")
            api.wait(api.post("/v1/discoveries", {"kind": "episode", "ids": {"tmdb_order": "62856/1/2"}}, 202), "failed")
            assert sql("SELECT entity_id FROM claim WHERE kind='episode' AND scheme='tvdb' AND value='1012'") == other
    print(
        "Reviewed orders · The Real O'Neals, 7 schemes, 19 placements, matching absolute and aired IDs, same-day TVDB episodes"
    )


def reviewed(api, stub, sql, cli, mid):
    # These are reviewed structured hints. Inputs, cuts and sidecars stay with the caller.
    for id, title, year, imdb in [
        (348, "Alien", 1979, "tt0078748"),
        (679, "Aliens", 1986, "tt0090605"),
        (78, "Blade Runner", 1982, "tt0083658"),
        (14161, "2012", 2009, "tt1190080"),
    ]:
        stub.routes[f"/3/movie/{id}"] = {"id": id, "title": title, "release_date": str(year), "imdb_id": imdb}
        api.fetch("movie", {"tmdb": str(id)})
    stub.routes["/3/tv/19885/season/1"] = {
        "id": 929000,
        "name": "Sherlock",
        "season_number": 1,
        "episodes": [{"episode_number": n, "season_number": 1, "name": f"Episode {n}"} for n in range(1, 4)],
    }
    season = api.fetch("season", {"tmdb_order": "19885/1"})
    links = api.get("/v1/catalog/" + season + "/links?relation=episode")["links"]
    assert [l["target"]["value"] for l in links] == [f"19885/1/{n}" for n in range(1, 4)]
    for n in range(1, 4):
        stub.routes[f"/3/tv/19885/season/1/episode/{n}"] = {
            "id": 929000 + n,
            "name": f"Episode {n}",
            "episode_number": n,
            "season_number": 1,
        }
        assert api.fetch("episode", {"tmdb_order": f"19885/1/{n}"}) == links[n - 1]["entity_id"]
    stub.routes["/3/tv/100565"] = {
        "id": 100565,
        "name": "86 EIGHTY-SIX",
        "original_name": "８６―エイティシックス―",
    }
    api.fetch("anime", {"tmdb": "100565"})
    stats = {}
    before = sum(stub.calls.values())
    for case in sample("matches.json"):
        domain = case["kind"]
        counts = stats.setdefault(domain, Counter())
        if case.get("input", "").endswith(".jpg"):
            assert case["expected"] == "ignore"
            counts["ignore"] += 1
            continue
        data = {k: v for k, v in case.items() if k in {"kind", "ids", "query", "year"}}
        result = api.post("/v1/discoveries", data)
        assert result == json.loads(cli("catalog", "discover", json.dumps(data)))
        state = result["state"]
        if state == "resolved":
            record = api.get("/v1/catalog/" + result["entity_id"])["record"]
            wrong = (
                case["expected"] != "match"
                or record["title"] != case["title"]
                or record["title"] == case.get("wrong")
            )
            counts["wrong_auto" if wrong else "match"] += 1
            assert not wrong, case
        else:
            counts["abstained"] += 1
            assert state == case["expected"], case
    assert sum(stub.calls.values()) == before
    print(
        "Reviewed discovery ·",
        [(k, c["match"], c["wrong_auto"], c["abstained"], c["ignore"]) for k, c in stats.items()],
        "in order of correct, wrong automatic, abstained, ignored",
    )
    path = "/v1/catalog/" + mid
    good = api.get(path)
    sql(
        "UPDATE source_record SET fresh_until=now() WHERE provider='tmdb' AND external='603' AND language='en-US'"
    )
    stub.routes["/3/movie/603"] = {"id": 603, "title": "Incomplete"}
    failed = api.wait(api.post(path + "/ensure", code=202), "failed")
    assert failed["error_code"] == "incomplete_response"
    saved, headers = api.send(path)
    assert saved == good and headers["x-heya-freshness"] == "stale"
    assert not api.get(path + "/sources")["sources"][-1]["fresh"]
    print("Partial refresh · omitted sections leave the last good revision readable and marked stale")


def fingerprints(api, stub, sql, cli, track):
    marker = "AQAA_MockEncodedChromaprint_12345678"

    def result(params):
        assert params == {"meta": ["recordings"], "duration": ["222"], "fingerprint": [marker]}
        return {
            "status": "ok",
            "results": [
                {"score": 0.65, "recordings": [{"id": mbid(22), "title": "Maybe"}]},
                {
                    "score": 1,
                    "recordings": [{"id": mbid(7), "title": "One recording", "artists": [{"name": "Ado"}]}],
                },
                {"score": 0.9, "recordings": [{"id": mbid(7), "title": "Duplicate"}]},
            ],
        }

    stub.routes["/v2/lookup"] = result
    path = "/v1/fingerprints"
    payload = {"duration": 222, "fingerprint": marker}
    api.post(path, {"duration": 10, "fingerprint": "bad format here!!!"}, 400)
    before = sql("SELECT head FROM stream")
    api.wait(api.post(path, payload, 202))
    found = api.post(path, payload)
    assert (
        found["state"] == "needs_selection"
        and len(found["candidates"]) == 2
        and found["candidates"][0]["title"] == "Ado — One recording"
    )
    assert sql("SELECT head FROM stream") == before
    private = {"candidate": found["candidates"][0]["candidate"]}
    other = Api(api.base, cli("client", "add", "fingerprints").strip())
    other.post("/v1/resolutions", private, 404)
    assert api.post("/v1/resolutions", private)["entity_id"] == track
    from flows import intent
    match = {**intent("recording"), **private}
    other.post("/v1/lookups", match, 404)
    assert api.post("/v1/lookups", match)["entity_id"] == track
    assert stub.calls["/v2/lookup"] == 1 and stub.calls["/ws/2/recording/" + mbid(7)] == 1
    assert sql("SELECT count(*) FROM fingerprint_input") == "0"
    assert marker not in sql("SELECT external,document FROM source_record WHERE provider='acoustid'")
    assert marker not in sql("SELECT args FROM river_job")
    stub.routes["/v2/lookup"] = {"status": "invalid"}
    other.wait(other.post(path, payload, 202), "failed")
    other.post(path, payload, 409)
    generation = next(
        r["generation"] for r in json.loads(cli("catalog", "failures")) if r["provider"] == "acoustid"
    )
    cli("catalog", "allow-resubmit", generation)
    stub.routes["/v2/lookup"] = result
    other.wait(other.post(path, payload, 202))
    assert other.post(path, payload)["candidates"][0]["candidate"] != private["candidate"]
    assert sql("SELECT count(*) FROM fingerprint_input") == "0"
    print(
        "Fingerprint · ranked opaque choices, no automatic merge, client isolation and removal of submitted evidence"
    )


def storefront_first(api,stub,sql):
    # One storefront published the artist, another referenced a stub. A real
    # crosswalk must preserve the published UUID in either arrival order.
    sql("UPDATE provider_gate SET interval_ms=15 WHERE provider IN ('apple','deezer')")
    def artist(deezer,apple,idx):
        stub.routes[f"/artist/{deezer}"]={"id":deezer,"name":"First store","nb_fan":123}
        stub.routes["/lookup"]={"results":[
            {"wrapperType":"artist","artistId":apple,"artistName":"Other store"},
            {"wrapperType":"collection","artistId":apple,"collectionId":apple+100,"collectionName":"Original album"},
        ]}
        stub.routes["/ws/2/artist/"+mbid(idx)]={
            "id":mbid(idx),"name":"Official Artist","type":"Person",
            "relations":[{"type":"streaming","url":{"resource":f"https://www.deezer.com/artist/{deezer}"}},
                         {"type":"streaming","url":{"resource":f"https://music.apple.com/jp/artist/{apple}"}}],
        }
    artist(7701,7702,7703)
    original=api.fetch("artist",{"apple":"7702"})
    # A track may already point at the as yet unpublished Deezer artist.
    stub.routes["/track/7704"]={"id":7704,"title":"Recording","duration":222,
        "artist":{"id":7701,"name":"Other store"},"contributors":[
            {"id":7701,"name":"Other store"},{"id":7722,"name":"Guest","role":"Featured"}]}
    track=api.fetch("recording",{"deezer":"7704"})
    path=f"/v1/catalog/{original}"
    before=api.get(path)
    credits=f"/v1/catalog/{track}/links?relation=artist_credit"
    previous=api.get(credits)["links"][0]["entity_id"]
    assert previous!=original
    assert api.fetch("artist",{"musicbrainz":mbid(7703),"apple":"7702"})==original
    after=api.get(path)
    assert after["revision"]>before["revision"]
    rec=after["record"]
    assert rec["ids"]=={"apple":"7702","deezer":"7701","musicbrainz":mbid(7703)}
    assert rec["title"]=="Official Artist" and rec["counts"]["store_release"]==1
    assert "Other store" in rec["aliases"]
    assert [l["title"] for l in api.get(credits)["links"]]==["Other store","Guest"]
    assert api.get(credits)["links"][0]["entity_id"]==original
    stub.routes["/lookup"]={"results":[{"wrapperType":"track","trackId":7705,"trackName":"Recording",
        "trackTimeMillis":221500,"artistId":7702,"artistName":"First store"}]}
    other=api.fetch("recording",{"apple":"7705"})
    matches=api.get(f"/v1/catalog/{track}/recordings")
    assert len(matches)==1 and matches[0]["id"]==other and matches[0]["confidence"]==80
    assert sql(f"SELECT redirect FROM entity WHERE id='{previous}'")==original
    # Two independently published profiles must never be destructively combined.
    artist(7711,7712,7713)
    one=api.fetch("artist",{"apple":"7712"})
    two=api.fetch("artist",{"deezer":"7711"})
    assert one!=two
    pending=api.post("/v1/discoveries",{"kind":"artist","ids":{"musicbrainz":mbid(7713)}},202)
    assert api.wait(pending,"failed")["error_code"]=="identity_conflict"
    assert api.get(f"/v1/catalog/{one}")["record"]["ids"]=={"apple":"7712"}
    assert api.get(f"/v1/catalog/{two}")["record"]["ids"]=={"deezer":"7711"}
    artist(7731,7732,7733)
    original=api.fetch("artist",{"deezer":"7731"})
    assert api.fetch("artist",{"musicbrainz":mbid(7733)})==original
    assert api.get(f"/v1/catalog/{original}")["record"]["metrics"]["deezer.fans"]==123
    # Even a supplied matching name and storefront ID cannot forge a bridge.
    artist(7741,7742,7743)
    evidence={"kind":"artist","ids":{"deezer":"7731","musicbrainz":mbid(7743)}}
    assert api.post("/v1/discoveries",evidence)["state"]=="needs_selection"
    assert api.get(f"/v1/catalog/{original}")["record"]["ids"]["musicbrainz"]==mbid(7733)
    print("Storefront first · retains UUIDs and albums, redirects untouched references, protects published artists")


def split_anime(service, stub, api):
    from acceptance import http

    stub.routes["/3/tv/8013"] = {
        "id": 8013, "name": "Two parts", "number_of_seasons": 1, "number_of_episodes": 13,
        "external_ids": {"tvdb_id": 8014},
        "seasons": [{"season_number": 0, "name": "Specials"}, {"season_number": 1, "name": "Season 1"}],
    }
    stub.routes["/3/tv/8013/season/1"] = {
        "id": 8015, "name": "Season 1", "season_number": 1,
        "watch/providers": {"results": {"US": {
            "link": "https://www.themoviedb.org/tv/8013/watch?locale=US",
            "flatrate": [{"provider_id": 8, "provider_name": "Native season service"}],
        }}},
        "episodes": [{"episode_number": n, "season_number": 1, "name": f"Part {n:02}"}
                     for n in range(1, 14)],
    }
    stub.routes["/3/tv/8013/season/1/episode/3"] = {
        "id": 8016, "name": "Part 03", "episode_number": 3, "season_number": 1,
    }
    stub.routes["/map/all"] = {"result": "success", "data": [
        {"tvdb": {"season": 1, "episode": n, "absolute": n},
         "anidb": {"season": 1 if n <= 2 else 2, "episode": n if n <= 2 else n - 2,
                   "absolute": n if n <= 2 else n - 2}}
        for n in range(14, 0, -1)
    ]}
    anime = api.fetch("anime", {"tmdb": "8013"})
    season = api.fetch("anime_season", {"tmdb_order": "8013/1"})
    episode = api.fetch("anime_episode", {"tmdb_order": "8013/1/3"})
    path = "/v1/catalog/" + anime
    before = stub.calls.copy()
    api.wait(api.post(path + "/ensure?section=numbering", code=202))
    data = api.get(path)["record"]["detail"]["data"]
    assert data["seasons"] == 2 and data["episodes"] == 13
    assert [(s["first_episode"], s["last_episode"]) for s in data["season_order"]] == [(1, 2), (3, 13)]
    first_id, second_id = (s["entity_id"] for s in data["season_order"])
    assert len({season,first_id,second_id})==3
    split = "/v1/catalog/" + second_id
    assert api.get(split)["record"]["ids"] == {"thexem_order":"8013/2"}
    assert {s["provider"] for s in api.get(split+"/sources")["sources"]}=={"tmdb","thexem"}
    assert api.get(split+"/links?relation=episode")["links"][0]["entity_id"] == episode
    assert api.get(path+"/links?relation=source_season")["links"][0]["entity_id"] == season
    assert api.post("/v1/discoveries",{"kind":"anime_season","ids":{"thexem_order":"8013/2"}})["entity_id"] == second_id
    revision = api.get(split)["revision"]
    page = api.get(path + "/links?order=thexem&season=2")
    assert [l["position"] for l in page["links"]] == list(range(3, 14))
    assert page["links"][0]["entity_id"] == episode
    assert page["links"][0]["target"]["value"] == "8013/1/3"
    service.cli("catalog", "rebuild", anime)
    service.cli("catalog","rebuild",season)
    service.cli("catalog","rebuild",second_id)
    assert api.get(split)["revision"] == revision
    assert page == api.get(path + "/links?order=thexem&season=2")
    with service.run("serve") as host:
        def detail(key):
            return http(host + "/catalog/" + key)[0].decode()
        overview = detail(anime)
        assert f'href="/catalog/{second_id}"' in overview
        assert "Part 02" not in detail(second_id) and "Part 03" in detail(second_id)
        assert "Specials" in overview and "Season 2" in overview and "TheXEM" in overview
        second = detail(season + "?order=thexem&season=2")
        assert "Part 03" in second and "Part 02" not in second and "11 episodes" in second
        assert "Part 02" in detail(season + "?order=tmdb")
        first = detail(episode)
        assert "Native season service" in detail(second_id) and "Native season service" in first
        assert f'href="/catalog/{second_id}"' in first
        assert "Season 2 · Episode 1" in first and 'aria-label="Previous: Part 02"' not in first
        assert 'aria-label="Next: Part 04"' in first and "Episode 1 of 11" in first
        preview = detail(page["links"][1]["entity_id"] + "?from=" + season)
        assert "Part 04" in preview and "E02" in preview and "order=thexem&amp;season=2" in preview
    assert stub.calls - before == {"/map/all": 1}
    print("TheXEM · two parts, stable targets, numeric order, bounded navigation, future entry ignored")


def seed(cli, stub, sql):
    artist = "/artist/987654"
    stub.routes[artist] = {"id": 987654, "name": "Seed artist"}
    stub.routes[artist + "/albums"] = {
        "data": [{"id": 987655, "title": "Linked album", "artist": {"id": 987654}}]
    }
    group = {"kind": "artist", "scheme": "deezer", "ids": ["987654"], "sections": ["discography"]}
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "seed.json"
        path.write_text(json.dumps([group, {**group, "ids": ["0"]}]))
        cli("catalog", "seed", str(path), success=False)
        assert sql("SELECT count(*) FROM source_record WHERE external='987654'") == "0"
        path.write_text(json.dumps([group]))
        for _ in range(2):
            assert json.loads(cli("catalog", "seed", str(path))) == {"ready": 2}
        assert stub.calls[artist] == stub.calls[artist + "/albums"] == 1
        assert not stub.calls["/album/987655"]
    print("Seed · validates before admission, waits for sections, reuses cached data, ignores linked albums")


def synchronization(api, stub, sql, cli, mid):
    first = api.get("/v1/changes?limit=1")
    assert first == json.loads(cli("catalog", "changes", "--limit", "1"))
    assert first["next"] == 1 and first["head"] > first["next"]
    cursor = first["stream_id"]
    api.get("/v1/changes?after=1", code=400)
    api.get(f"/v1/changes?stream_id={cursor}&after=9999999", code=409)
    api.get("/v1/changes?limit=501", code=400)
    api.post("/v1/batch", {"items": [{"id": mid}] * 101}, 400)
    previous = api.get("/v1/catalog/" + mid)
    # Cold client holds a fallback translation with the same revision number.
    batch = {
        "items": [
            {"id": mid, "revision": previous["revision"]},
            {"id": mid, "language": "da-DK", "revision": previous["revision"]},
            {"id": mbid(999)},
        ]
    }
    result = api.post("/v1/batch", batch)
    assert [r["state"] for r in result] == ["unchanged", "changed", "unknown"]
    assert result == json.loads(cli("catalog", "batch", json.dumps(batch)))
    stub.routes["/shows/299"] = {"id": 299, "name": "Fixture with no common ID"}
    losing = api.fetch("tv", {"tvmaze": "299"})
    winner = api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": "2004"}})["entity_id"]
    gone = api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": "1963"}})["entity_id"]
    local = {
        "original": losing,
        "current": losing,
        "custom_title": "My title",
        "saved": api.get("/v1/catalog/" + losing),
    }
    head = api.get("/v1/changes")["head"]
    cli(
        "catalog",
        "correct",
        "merge",
        losing,
        "--target",
        winner,
        "--actor",
        "fixture",
        "--reason",
        "confirmed",
    )
    cli("catalog", "correct", "retire", gone, "--actor", "fixture", "--reason", "withdrawn")
    cli("catalog", "rebuild", gone, success=False)
    assert api.get("/v1/catalog/" + losing)["record"]["id"] == winner
    api.get("/v1/catalog/" + gone, code=410)
    assert api.post("/v1/discoveries", {"kind": "tv", "ids": {"tmdb": "1963"}})["state"] == "no_match"
    outcome = api.post("/v1/batch", {"items": [{"id": losing}, {"id": gone}]})
    assert (
        outcome[0]["state"] == "redirect"
        and outcome[0]["target"] == winner
        and outcome[1]["state"] == "deleted"
    )
    changes = []
    while True:
        path = f"/v1/changes?stream_id={cursor}&after={head}&limit=2"
        page = api.get(path)
        assert page == api.get(path)
        changes += page["changes"]
        head = page["next"]
        if head == page["head"]:
            break
    assert [c["action"] for c in changes].count("redirect") == 1
    assert changes[-1]["action"] == "delete"
    for event in changes * 2:
        if event["entity_id"] == local["current"] and event["action"] == "redirect":
            local["current"] = event["target"]
    assert (
        local["current"] == winner
        and local["saved"]["record"]["id"] == losing
        and local["custom_title"] == "My title"
    )
    assert api.post("/v1/discoveries", {"kind": "tv", "ids": {"tvmaze": "299"}})["entity_id"] == winner
    print("Synchronization · batch parity, committed replay, redirect, retirement and retained local choice")
    return cursor, head, local


def recovery(base, execute, token, saved):
    cursor, head, local = saved
    execute.restore("metadata", "recovered")
    recovered = Service("heya-metadata", base + "/recovered")
    recovered.cli("migrate")
    new_id = json.loads(recovered.cli("catalog", "reset-stream"))
    assert new_id != cursor
    with recovered.run("serve") as url:
        api = Api(url, token)
        assert api.get(f"/v1/changes?stream_id={cursor}&after={head}", code=409)["code"] == "reset_cursor"
        first = api.get("/v1/changes")
        assert first["head"] == head and first["stream_id"] == new_id
        assert api.post("/v1/batch", {"items": [{"id": local["original"]}]})[0]["target"] == local["current"]
    print("Restore · pg_dump, clean PostgreSQL database, migration, cursor reset and reconciliation")


def franchise(api, stub, sql, cli, anime):
    import tempfile
    from concurrent.futures import ThreadPoolExecutor

    path = "/v1/catalog/" + anime
    original = api.get(path)["record"]
    calls = stub.calls.copy()
    with tempfile.TemporaryDirectory() as tmp:
        files = []
        for aid, category, title in [
            (16000, "TV Series", "Part One"),
            (16001, "TV Series", "Part Two"),
            (16004, "Movie", "Franchise Movie"),
            (16005, "OVA", "Side Story"),
            (16006, "ONA", "Online Special"),
        ]:
            xml = Path(tmp) / f"{aid}.xml"
            files.append(str(xml))
            xml.write_text(
                f'<anime id="{aid}"><type>{category}</type><titles><title type="main">{title}</title>'
                '<title type="official" xml:lang="ja">テスト</title></titles>'
                '<relatedanime><anime id="16000" type="Prequel">Part One</anime></relatedanime></anime>'
            )
        with ThreadPoolExecutor(max_workers=5) as executor:
            list(executor.map(lambda filename: cli("catalog", "import", anime, "anidb", filename), files))
        saved = api.get(path)
        cli("catalog", "import", anime, "anidb", str(xml))
    assert saved == api.get(path) and saved["record"]["title"] == original["title"]
    entries = api.get(path + "/links?relation=franchise")["links"]
    assert [r["role"] for r in entries] == ["TV Series", "TV Series", "Movie", "OVA", "ONA"]
    assert len({r["entity_id"] for r in entries}) == 5
    assert all(r["titles"]["ja"] == "テスト" for r in entries)
    assert entries[1]["entity_id"] == api.get(path + "/links?relation=cour")["links"][1]["entity_id"]
    assert api.get(path + "/links?relation=related_anime")["links"][0]["entity_id"] == entries[0]["entity_id"]
    assert stub.calls == calls and "anidb" not in saved["record"]["ids"]
    assert len([r for r in api.get(path + "/sources")["sources"] if r["provider"] == "anidb"]) == 5
    print(
        "Franchise · two mapped parts, movie, OVA and ONA coexist without replacing the series or fetching links"
    )


def catalogue_layers(service, stub, sql, api, artist, track):
    from acceptance import http
    import os
    import subprocess

    def backend(*args):
        env = {k: v for k, v in os.environ.items() if not k.startswith("HEYA_")}
        env.update(HEYA_METADATA_URL=api.base, HEYA_METADATA_TOKEN=api.token)
        result = subprocess.run([BACKEND, "metadata", *args], env=env,
                                capture_output=True, text=True, timeout=15, check=True)
        assert api.token not in result.stdout + result.stderr
        return json.loads(result.stdout)

    def identity(kind, scheme, value):
        return api.post("/v1/discoveries", {"kind": kind, "ids": {scheme: value}})["entity_id"]

    movie = identity("movie", "tmdb", "603")
    tv = identity("tv", "tmdb", "1200")
    season = identity("season", "tmdb_order", "1200/0")
    episode = identity("episode", "tmdb_order", "1200/0/1")
    anime = identity("anime", "tmdb", "1200")
    anime_season = api.fetch("anime_season", {"tmdb_order": "1200/0"})
    anime_episode = api.fetch("anime_episode", {"tmdb_order": "1200/0/1"})
    album = identity("release_group", "musicbrainz", mbid(3))
    release = identity("release", "musicbrainz", mbid(4))
    remaster = identity("release", "musicbrainz", mbid(5))
    work = identity("work", "musicbrainz", mbid(8))
    before = stub.calls.copy()
    state = "SELECT head,(SELECT count(*) FROM river_job) FROM stream"
    if BACKEND:
        assert backend("anime-titles","探検")[0]["series"]==[anime]
        assert backend("recording-matches",track)==api.get(f"/v1/catalog/{track}/recordings")
    checkpoint = sql(state)
    with service.run("serve") as url:
        def html(path):
            body, headers = http(url + path)
            assert headers["Cache-Control"] == "private, no-store"
            return body.decode()

        def linked(doc, entity):
            return f'href="/catalog/{entity}"' in doc or f'href="/catalog/{entity}?from=' in doc

        def detail(id):
            return html("/catalog/" + id)

        top = html("/catalog")
        people = html(f"/catalog/{movie}?tab=artwork")
        assert "Cast portraits" in people and "Keanu Reeves" in people
        assert "/original/8RZLOyYGsoRe9p44q3xin9QkMHv.jpg" in people
        assert "/w185/8RZLOyYGsoRe9p44q3xin9QkMHv.jpg" in detail(movie)
        assert 'class="title-logo"' in top and "/w500/show-logo.png" in top
        for group, series, parent, child in [
            ("tv", tv, season, episode), ("anime", anime, anime_season, anime_episode)
        ]:
            page = html("/catalog?group=" + group)
            assert linked(page, series)
            assert 'class="title-logo"' not in page
            assert "/w500/show-logo.png" in detail(series)
            for record in [parent, child]:
                assert 'class="title-logo"' not in detail(record)
                assert not linked(page, record) and not linked(top, record)
            assert linked(detail(series), parent)
            assert not linked(detail(series), child)
            assert 'id="rel-episode"' not in detail(series) and 'id="rel-placement"' not in detail(series)
            assert linked(detail(parent), child)
            assert linked(detail(child), parent) and linked(detail(child), series)
        assert not linked(html("/catalog?group=anime"), tv)
        assert not linked(html("/catalog?group=tv"), anime)
        music_page = html("/catalog?group=music")
        assert linked(music_page, mbid(1)) and not linked(music_page, artist)
        assert 'Newest first' in music_page.split('aria-label="Sort catalogue">')[1].split('</summary>')[0]
        assert 'Latest 2026-03-02' in music_page
        for record in [album, release, remaster, track, work]:
            assert not linked(music_page, record) and not linked(top, record)
        assert linked(detail(artist), album)
        assert 'data-video-id="synthetic01"' in detail(tv)
        endpoint = f"/v1/catalog/{artist}/discography"
        http(api.base + endpoint, 401)
        api.get(f"/v1/catalog/{episode}/discography", code=404)
        items = api.get(endpoint)["items"]
        if BACKEND:
            assert backend("discography", artist) == api.get(endpoint)
            assert backend("get", artist) == api.get(f"/v1/catalog/{artist}")
            assert backend("sources", artist) == api.get(f"/v1/catalog/{artist}/sources")
            assert backend("links", artist, "--relation", "store_release") == api.get(f"/v1/catalog/{artist}/links?relation=store_release")
            assert backend("search", "Ado", "--kind", "artist") == api.get("/v1/search?q=Ado&kind=artist")
        assert items[0]["title"] == "Digital edition" and items[-1]["date"] is None
        digital = [item for item in items if item["title"] == "Digital edition"]
        assert len(digital) == 1
        assert {v["source"] for v in digital[0]["versions"]} == {"apple", "deezer"}
        assert len(digital[0]["track_lists"]) == 1
        assert "title_and_year" in digital[0]["grouped_by"]
        assert detail(artist).count("<b>Digital edition</b>") == 1
        first = digital[0]["track_lists"][0]
        assert 'class="versions"' not in detail(first)
        assert "All Video Version" in detail(first + "?tab=sources")
        ids = [row["entity_id"] for row in digital[0]["versions"]]
        original = api.get(f"/v1/catalog/{artist}/links?relation=store_release")
        def review(action, members, success=True):
            output = service.cli("catalog", "grouping", action, artist, *members,
                                 "--actor", "test", "--reason", "private review", success=success)
            if success:
                assert json.loads(output) == api.get(endpoint)
                assert "private review" not in output
        review("join", [ids[0], episode], success=False)
        assert sql("SELECT count(*) FROM discography_decision") == "0"
        review("separate", ids)
        assert len(api.get(endpoint)["items"]) == len(items) + 1
        review("join", ids)
        assert api.get(endpoint)["items"][0]["grouped_by"] == ["operator_review"]
        review("reset", ids)
        assert api.get(endpoint)["items"] == items
        assert sql("SELECT count(*) FROM discography_decision") == "6"
        local = Api(url, "local")
        panel = f"/catalog/{artist}/grouping"
        payload = {"action":"separate","members":ids,"reason":"test pressings"}
        headers = {"Origin":url, "X-Heya-Local":"review"}
        local.send(panel,payload,403,{"Origin":url})
        local.send(panel,payload,403,{**headers,"Origin":"http://evil.invalid"})
        local.send(panel,{**payload,"members":[episode]},400,headers)
        assert sql("SELECT count(*) FROM discography_decision") == "6"
        local.send(panel,payload,204,headers)
        assert len(api.get(endpoint)["items"])==len(items)+1
        local.send(panel,{**payload,"action":"join"},204,headers)
        assert any(item.get("confidence")==100 for item in api.get(endpoint)["items"])
        local.send(panel,{**payload,"action":"reset"},204,headers)
        assert api.get(endpoint)["items"] == items
        assert original == api.get(f"/v1/catalog/{artist}/links?relation=store_release")
        sources = detail(album + "?tab=sources")
        assert linked(sources, release) and linked(sources, remaster)
        assert 'class="versions"' not in detail(album)
        assert detail(album).count('class="track-no"') == 3
        assert linked(detail(album), track) and 'class="paging"' not in detail(album)
        assert 'class="paging"' not in detail(artist)
        assert "https://is1-ssl.mzstatic.com/image/300x300bb.jpg" in detail(artist)
        assert linked(detail(release), track) and linked(detail(track), work)
        assert not linked(detail(artist), release) and not linked(detail(artist), remaster)
        assert linked(detail(artist), track) and linked(detail(artist), work)
        assert not linked(html("/?q=One+recording"), track)
        assert any(hit["id"]==track for hit in api.get("/v1/search?kind=recording&q=One+recording"))
        assert "No records found" in html("/?q=unknown-catalogue-fixture")
        assert "MusicBrainz" in html("/providers")
        assert "Field selection" in html(f"/catalog/{artist}?tab=sources")
        assert "Copy JSON" in html(f"/catalog/{artist}?tab=json")
        http(url + "/?sort=bogus", 400)
        http(url + "/?group=bogus", 400)
    assert sql(state) == checkpoint and stub.calls == before
    print("Catalogue · series and anime layers, credited artists, both editions and work, no browsing jobs")


def local_lookups(service, stub, sql, api, artist):
    from acceptance import http

    edition = sql("SELECT entity_id FROM claim WHERE kind='release' AND scheme='apple' AND value='900'")
    endpoint = f"/catalog/{artist}/lookup/{edition}"
    http(api.base + endpoint, 403, "POST")
    album = {
        "wrapperType": "collection", "collectionId": 900, "collectionName": "Digital edition",
        "artistId": 5678, "artistName": "Ado",
        "artworkUrl100": "https://is1-ssl.mzstatic.com/image/100x100bb.jpg",
    }
    tracks = [
        {"wrapperType": "track", "kind": "song", "collectionId": 900, "trackId": 3000+n,
         "trackName": f"Test track {n}", "trackNumber": n, "discNumber": 1, "trackTimeMillis": 123000,
         "artistName": "Ado", "artistId": 5678, "collectionName": "Digital edition"}
        for n in range(1, 38)
    ]
    def apple(query):
        if query["id"] == ["900"]:
            assert query["entity"] == ["song"]
            return {"results": [album, *tracks, {**tracks[0], "collectionId": 123}]}
        assert query["id"] == ["3037"]
        return {"results": [tracks[-1]]}

    stub.routes["/lookup"] = apple
    with service.run("serve") as host:
        before = stub.calls.copy()
        headers = {"Origin": host, "X-Heya-Local": "lookup"}
        preview = http(f"{host}/catalog/{edition}?from={artist}")[0]
        assert b"Digital edition" in preview and endpoint.encode() in preview
        http(host + endpoint, 403, "POST", {"Origin": host})
        http(host + endpoint, 403, "POST", {**headers, "Origin": "https://example.test"})
        http(host + f"/catalog/{edition}/lookup/{artist}", 404, "POST", headers)
        assert json.loads(http(host + endpoint)[0]) == "unknown" and stub.calls == before

        def open_link(path):
            assert json.loads(http(host + path, 200, "POST", headers)[0]) == "pending"
            eventually(lambda: json.loads(http(host + path)[0]) == "ready")
            assert json.loads(http(host + path, 200, "POST", headers)[0]) == "ready"

        open_link(endpoint)
        recording = sql("SELECT entity_id FROM claim WHERE kind='recording' AND scheme='apple' AND value='3037'")
        page = http(f"{host}/catalog/{edition}")[0]
        assert page.count(b'class="track-no"') == 37 and b'Test track 37' in page
        assert f'/catalog/{recording}?from={edition}'.encode() in page and b'class="paging"' not in page
        assert stub.calls["/lookup"] == before["/lookup"] + 1
        open_link(f"/catalog/{edition}/lookup/{recording}")
        assert b"2:03" in http(f"{host}/catalog/{recording}")[0]
        assert stub.calls["/lookup"] == before["/lookup"] + 2
    print("Local lookups · origin, stored references, complete track list, click through, no fan-out")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        sql = lambda s: execute(s, "metadata")
        baseline(service.cli, sql)
        token = service.cli("client", "add", "test").strip()
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            mid = movies(api, stub, sql, service.cli)
            relationships(api, stub, sql, service.cli, mid)
            anime = episodic(api, stub, sql, service.cli)
            anime_orders(api, stub, sql, service.cli, anime)
            artist, track = music(api, stub, sql, service.cli)
            extras(api, stub, sql, service.cli, artist, track)
            fingerprints(api, stub, sql, service.cli, track)
            orders(api, stub, sql, service.cli)
            reviewed(api, stub, sql, service.cli, mid)
            franchise(api, stub, sql, service.cli, anime)
            catalogue_layers(service, stub, sql, api, artist, track)
            local_lookups(service, stub, sql, api, artist)
            split_anime(service, stub, api)
            seed(service.cli, stub, sql)
            storefront_first(api,stub,sql)
            saved = synchronization(api, stub, sql, service.cli, mid)
        recovery(base, execute, token, saved)
