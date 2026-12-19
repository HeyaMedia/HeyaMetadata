"""Regional offers, trailer selection and cache reuse on a disposable catalogue."""

import tempfile

from catalog import Api, Service, Stub, eventually, postgres
from acceptance import http
from flows import intent, outcome


def hero(api, uid, query="", language="en-DK"):
    body, _ = http(api.base + "/catalog/" + uid + query, headers={"Accept-Language": language})
    return body.decode().split("<body>", 1)[1].split("</article>", 1)[0]


def provider(number, name, rank, logo="/logo.png"):
    return {"provider_id": number, "provider_name": name, "display_priority": rank, "logo_path": logo}


def video(key, name="Trailer", role="Trailer", site="YouTube"):
    return {"site": site, "key": key, "type": role, "name": name}


def movie(api, stub, sql, cli):
    url = "https://www.themoviedb.org/movie/77-flower/watch?locale="
    first, second = provider(10, "First", 1), provider(5, "Second", 10)
    dk = {
        "link": url + "DK",
        "flatrate": [second, first, first],
        "rent": [first],
        "free": [provider(7, "Library", 3, "/../bad")],
        "ads": [provider(9, "Adverts", 2)],
    }
    us = {"link": url + "US", "buy": [provider(3, "Store", 1)]}
    regions = {
        "DK": dk,
        "US": us,
        "GB": {**dk, "link": "https://invalid.example/movie/77/watch?locale=GB"},
        "ES": {**dk, "link": url + "US"},
        "DE": {**dk, "link": url.replace("77-", "78-") + "DE"},
        "CA": {**dk, "link": "https://www.themoviedb.org/tv/77/watch?locale=CA"},
    }
    data = {
        "id": 77,
        "title": "Flower",
        "watch/providers": {"results": regions},
        "videos": {"results": [
            video("teaser12345", "Official teaser", "Teaser"),
            video("wrongsite12", "Official trailer", site="Vimeo"),
            video("bad-key!", "Official trailer"),
            video("trailer1234"),
            video("official_77", "Official trailer"),
        ]},
    }

    def detail(query):
        assert "watch/providers" in query["append_to_response"][0].split(",")
        return data

    stub.routes["/3/movie/77"] = detail
    # A primary lookup with an explicit watch section should cost only one call.
    lookup = intent("movie", {"tmdb": "77"}, ["watch"])
    uid = outcome(api, api.post("/v1/lookups", lookup, code=202))["entity_id"]
    eventually(lambda: sql("SELECT count(*) FROM lookup_extra") == "0")
    path = "/v1/catalog/" + uid
    record, headers = api.send(path)
    watch = record["record"]["watch"]
    assert watch["attribution"] == "JustWatch" and set(watch["regions"]) == {"DK", "US"}
    assert watch["regions"]["DK"] == {
        "url": url + "DK",
        "offers": {"stream": ["10", "5"], "free": ["7"], "ads": ["9"], "rent": ["10"]},
    }
    assert watch["providers"]["10"]["logo_path"] == "/logo.png"
    assert watch["providers"]["7"]["logo_path"] is None
    assert api.get("/v1/movies/tmdb/77")["movie"]["title"] == "Flower"
    assert api.post(path + "/ensure?section=watch&language=ja-JP")["state"] == "resolved"
    before = sql("SELECT count(*) FROM river_job")
    body = hero(api, uid, "?language=ja-JP", "en-GB,en-DK,da-DK")
    assert url + "DK" in body and "locale=US" not in body
    assert "JustWatch" not in body and 'class="via"' not in body
    assert 'title="First · Stream · DK"' in body and 'aria-label="First, Stream, DK"' in body
    footer = http(api.base + "/catalog/" + uid)[0].decode().split('<footer class="wrap">')[1]
    assert 'href="https://www.justwatch.com/">JustWatch</a>' in footer
    assert body.count('class="offer"') == 4 and body.index("First · Stream") < body.index("Second · Stream")
    assert 'src="/images/v1/' in body
    assert 'data-video-id="official_77"' in body
    assert 'title="Store · Buy · US"' in hero(api, uid, "?region=se")
    assert url + "US" in hero(api, uid, "?region=us")
    assert url + "DK" in hero(api, uid, "?region=bad")
    cli("catalog", "rebuild", uid)
    api.get(path, code=304, headers={"If-None-Match": headers["ETag"]})
    assert sql("SELECT count(*) FROM river_job") == before and stub.calls == {"/3/movie/77": 1}

    # A missing section must not wipe the previous result on a detail refresh.
    del data["watch/providers"]
    sql("UPDATE source_record SET fresh_until=now() WHERE external='77'")
    api.wait(api.post(path + "/ensure", code=202), "failed")
    assert api.get(path)["record"]["watch"] == watch


def series(api, stub, sql):
    url = "https://www.themoviedb.org/tv/50/watch?locale=DK"
    source = "/3/tv/50"
    offer = {"link": url, "flatrate": [provider(1, "TV service", 1)]}
    stub.routes[source] = {
        "id": 50, "name": "Show", "videos": {"results": [video("show_123456")]},
        "seasons": [{"season_number": 1, "name": "First season"}],
    }
    uid = api.fetch("tv", {"tmdb": "50"})
    path = "/v1/catalog/" + uid
    initial = api.get(path)
    assert "watch" not in initial["record"]
    stub.routes[source + "/watch/providers"] = {"id": 50, "results": {"DK": offer}}
    api.wait(api.post(path + "/ensure?section=watch", code=202))
    saved = api.get(path)
    assert saved["revision"] == initial["revision"] + 1
    assert saved["record"]["counts"] == initial["record"]["counts"]
    assert api.post(path + "/ensure?section=watch")["state"] == "resolved"

    # TV and anime can use the same numeric TMDb path. No cross-kind fallback.
    stub.routes[source]["watch/providers"] = {"results": {}}
    stub.routes[source]["videos"] = {"results": [video("anime_12345")]}
    anime = api.fetch("anime", {"tmdb": "50"})
    assert api.post("/v1/catalog/" + anime + "/ensure?section=watch")["state"] == "resolved"
    stub.routes[source + "/season/1"] = {"id": 100, "name": "Season 1", "season_number": 1}
    stub.routes[source + "/season/1/episode/1"] = {
        "id": 101, "name": "Pilot", "season_number": 1, "episode_number": 1, "show_id": 50,
        "videos": {"results": [video("ep1_1234567")]},
    }
    season = api.fetch("season", {"tmdb_order": "50/1"})
    episode = api.fetch("episode", {"tmdb_order": "50/1/1"})
    anime_season = api.fetch("anime_season", {"tmdb_order": "50/1"})
    for target in [uid, season, episode]:
        body = hero(api, target)
        trailer = "ep1_1234567" if target == episode else "show_123456"
        assert url in body and f'data-video-id="{trailer}"' in body
    for target in [anime, anime_season]:
        body = hero(api, target)
        assert 'class="elsewhere watch"' not in body and 'data-video-id="anime_12345"' in body
    assert stub.calls[source + "/watch/providers"] == 1

    # A valid empty response clears outdated offers. A wrong ID cannot.
    sql("UPDATE source_record SET fresh_until=now() WHERE external='50/watch/providers'")
    stub.routes[source + "/watch/providers"] = {"id": 51, "results": {}}
    api.wait(api.post(path + "/ensure?section=watch", code=202), "failed")
    assert url in hero(api, episode)
    stub.routes[source]["watch/providers"] = {"results": {}}
    stub.routes[source]["videos"] = {"results": [video("show_123456")]}
    sql("UPDATE source_record SET fresh_until=now() WHERE kind='tv' AND external='50'")
    api.wait(api.post(path + "/ensure", code=202))
    assert api.get(path)["record"]["watch"]["regions"] == {}
    assert 'class="elsewhere watch"' not in hero(api, episode)


def schedules(api, stub, sql, cli):
    homepage = "https://www.netflix.com/title/71000001"
    tmdb = "https://www.themoviedb.org/tv/71-the-show/watch?locale="
    netflix = provider(8, "Netflix", 1)
    stub.routes["/3/tv/71"] = {
        "id": 71, "name": "Primary", "homepage": "https://example.org/studio",
        "external_ids": {"tvdb_id": 710, "imdb_id": "tt1111777"},
        "watch/providers": {"results": {
            "DK": {"link": tmdb + "DK", "flatrate": [netflix, provider(350, "Apple TV", 3)]},
            "US": {"link": tmdb + "US", "rent": [netflix]},
        }},
    }
    tv = api.fetch("tv", {"tmdb": "71"})
    path = "/v1/catalog/" + tv
    before, headers = api.send(path)
    assert homepage not in hero(api, tv)

    def redirect(query):
        assert query == {"thetvdb": ["710"]}
        return 301, {}, {"Location": "https://api.tvmaze.com/shows/712"}

    def show(query):
        assert sorted(query["embed[]"]) == ["cast", "nextepisode", "previousepisode"]
        return {
            "id": 712, "name": "Secondary", "officialSite": homepage,
            "externals": {"thetvdb": 710, "imdb": "tt1111777"},
            "webChannel": {"name": "Netflix", "country": {"code": "DK", "timezone": "Europe/Copenhagen"}},
            "schedule": {"days": ["Friday"], "time": "20:00"},
            "_embedded": {
                "cast": [{"person": {"name": "Actor", "id": 200}}],
                "nextepisode": {"name": "Tomorrow", "season": 1, "number": 2, "airdate": "2027-01-08",
                                "airstamp": "2027-01-08T19:00:00+00:00"},
                "previousepisode": {"season": 1, "number": 1, "airdate": "2027-01-01"},
            },
        }

    stub.routes["/lookup/shows"] = redirect
    stub.routes["/shows/712"] = show
    receipt = api.wait(api.post(path + "/ensure?section=tvmaze", code=202))
    assert receipt["attempts"] == 2 and receipt["entity_id"] == tv
    current = api.get(path, headers={"If-None-Match": headers["ETag"]})
    r = current["record"]
    assert current["revision"] == before["revision"] + 1 and r["title"] == "Primary"
    assert r["ids"]["tvmaze"] == "712" and r["evidence"]["broadcast"]["source"] == "tvmaze"
    assert r["detail"]["data"]["homepage"] == "https://example.org/studio"
    b = r["detail"]["data"]["broadcast"]
    assert b["web_channel"] == "Netflix" and b["country"] == "DK" and b["days"] == ["Friday"]
    assert b["next"]["airstamp"] == "2027-01-08T19:00:00+00:00" and b["previous"]["number"] == 1
    assert r["watch"]["providers"]["8"]["title_url"] == homepage
    assert "title_url" not in r["watch"]["providers"]["350"]
    assert api.post(path + "/ensure?section=tvmaze&language=fr")["state"] == "resolved"
    assert stub.calls["/lookup/shows"] == stub.calls["/shows/712"] == 1
    assert homepage in hero(api, tv) and tmdb + "DK" in hero(api, tv)
    assert homepage not in hero(api, tv, "?region=US") and tmdb + "US" in hero(api, tv, "?region=US")
    page = http(api.base + "/catalog/" + tv)[0].decode()
    assert "Friday · 20:00" in page and "Copenhagen time" in page and "S01 E02 · 2027-01-08" in page
    assert "&amp;region=DK#details" in http(api.base + "/catalog/" + tv + "?region=dk")[0].decode()
    assert "www.tvmaze.com/shows/712" in page and "CC BY-SA 4.0" in page
    cli("catalog", "rebuild", tv)
    assert api.get(path)["revision"] == current["revision"]

    def season(query):
        assert "watch/providers" in query["append_to_response"][0].split(",")
        return {
            "id": 713, "name": "One", "season_number": 1,
            "watch/providers": {"results": {"DK": {"link": tmdb + "DK", "flatrate": [netflix]}}},
        }

    stub.routes["/3/tv/71/season/1"] = season
    stub.routes["/3/tv/71/season/1/episode/1"] = {
        "id": 714, "name": "Episode one", "season_number": 1, "episode_number": 1,
    }
    uid = api.fetch("season", {"tmdb_order": "71/1"})
    episode = api.fetch("episode", {"tmdb_order": "71/1/1"})
    route = "/v1/catalog/" + uid + "/ensure?section=watch"
    assert api.post(route)["state"] == "resolved"
    for target in (uid, episode):
        assert homepage in hero(api, target) and "Apple TV" not in hero(api, target)
        assert 'class="elsewhere watch"' not in hero(api, target, "?region=US")
    assert not stub.calls["/3/tv/71/season/1/watch/providers"]
    sql("UPDATE source_record SET fresh_until=now() WHERE kind='season' AND external='71/1'")
    endpoint = "/3/tv/71/season/1/watch/providers"
    stub.routes[endpoint] = {"id": 713, "results": {"DK": {
        "link": tmdb + "DK", "free": [provider(66, "Season only", 1)]}}}
    api.wait(api.post(route, code=202))
    assert "Season only" in hero(api, episode) and homepage not in hero(api, episode)
    sql("UPDATE source_record SET fresh_until=now() WHERE kind='season'")
    stub.routes[endpoint] = {"id": 71, "results": {}}
    api.wait(api.post(route, code=202), "failed")
    assert "Season only" in hero(api, episode) and homepage in hero(api, tv)

    # Neither a namesake nor a redirect to another host can establish identity.
    for n, location in [(72, "https://unrelated.example/shows/716"), (73, "/shows/716")]:
        stub.routes[f"/3/tv/{n}"] = {"id": n, "name": "Other", "external_ids": {"imdb_id": f"tt11111{n}"}}
        stub.routes["/lookup/shows"] = 301, {}, {"Location": location}
        stub.routes["/shows/716"] = {"id": 716, "name": "Other", "externals": {"imdb": "tt0000001"}}
        other = api.fetch("anime", {"tmdb": str(n)})
        item = "/v1/catalog/" + other
        result = api.wait(api.post(item + "/ensure?section=tvmaze", code=202), "failed")
        assert result["attempts"] == (1 if n == 72 else 2)
        assert "tvmaze" not in api.get(item)["record"]["ids"]
    assert stub.calls["/shows/716"] == 1


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin, tempfile.TemporaryDirectory() as folder:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin,
                          HEYA_METADATA_IMAGE_CACHE_DIR=folder)
        service.cli("migrate")
        token = service.cli("client", "add", "availability").strip()

        def sql(query):
            return execute(query, "metadata")

        with service.run("serve") as host, service.run("worker"):
            api = Api(host, token)
            movie(api, stub, sql, service.cli)
            series(api, stub, sql)
            schedules(api, stub, sql, service.cli)
    print("Schedules · verified TVmaze IDs, cached airings, native season offers and provider title links")
    print("Watch · regional offers, parent inheritance, trailers, read-only rendering and refresh safety")
