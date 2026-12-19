"""Automatic enrichment uses configured providers and follows verified claims only."""
import json
from concurrent.futures import ThreadPoolExecutor

from acceptance import http
from catalog import Api, Service, Stub, eventually, postgres
from flows import intent, outcome


def run(service, sql, stub):
    service.cli("migrate")
    sql("UPDATE provider_gate SET interval_ms=10")
    token = service.cli("client", "add", "enrichment").strip()
    visitor = {"Host": "heya.media", "X-Forwarded-For": "203.0.113.8", "User-Agent": "Mozilla/5.0"}
    stub.routes.update({
        "/3/tv/12": {"id": 12, "name": "First", "external_ids": {"imdb_id": "tt1111111"},
                     "recommendations": {"results": [{"id": 45, "name": "Neighbor", "media_type": "tv"}]}},
        "/lookup/shows": (301, {}, {"Location": "https://api.tvmaze.com/shows/712"}),
        "/shows/712": {"id": 712, "name": "First", "externals": {"thetvdb": 99, "imdb": "tt1111111"}},
        "/v3.2/tv/99": {"thetvdb_id": "99", "tvposter": [{"url": "https://assets.fanart.tv/fanart/poster.jpg"}]},
        "/omdb": {"Response": "True", "Type": "series", "imdbID": "tt1111111",
                  "Ratings": [{"Source": "Internet Movie Database", "Value": "8.3/10"}]},
        "/3/movie/77": {"id": 77, "title": "Already here", "imdb_id": "tt2222222"},
        "/3/tv/13": {"id": 13, "name": "Second", "external_ids": {"tvdb_id": 98}},
        "/3/tv/14": {"id": 14, "name": "Third", "external_ids": {"tvdb_id": 97}},
        "/anime-list-mini.json": [
            {"tvdb_id": 98, "anidb_id": 31, "kitsu_id": 790, "season": {"tvdb": 1}},
            {"tvdb_id": 97, "anidb_id": 32, "kitsu_id": 791, "season": {"tvdb": 2}},
            {"tvdb_id": 97, "anidb_id": 33, "kitsu_id": 791, "season": {"tvdb": 0}},
            {"tvdb_id": 99, "anidb_id": 34, "kitsu_id": 792, "season": {"tvdb": 1}},
        ],
        "/api/edge/anime/790": {"data": {"type": "anime", "id": "790",
                                         "attributes": {"canonicalTitle": "A verified cour"}}},
    })
    with service.run("serve") as url:
        api = Api(url, token)
        with service.run("worker"):
            movie = api.fetch("movie", {"tmdb": "77"})
        # The HTTP process has no credentials, even when the worker restarts.
        service.env["HEYA_METADATA_ENABLED"] = "omdb,tvmaze,fanart,anime_lists,kitsu,thexem"
        with service.run("worker"):
            ticket = api.post("/v1/lookups", intent("tv", {"tmdb": "12"}), 202)
            uid = outcome(api, ticket)["entity_id"]
            path = "/catalog/" + uid
            # Poll status without reading this entity, proving cold publication did the work.
            eventually(lambda: stub.calls["/v3.2/tv/99"] == 1)
            eventually(lambda: not api.get(path + "/enrichment")["pending"])
            record = api.get("/v1" + path)["record"]
            assert record["ids"]["tvdb"] == "99" and record["ids"]["tvmaze"] == "712"
            assert any(r["source"] == "omdb" and r["value"] == 8.3 for r in record["ratings"])
            assert any(a["source"] == "fanart" for a in record["artwork"])
            assert stub.calls["/map/all"] == 1 and stub.calls["/3/tv/45"] == 0
            assert stub.calls["/lookup/shows"] == stub.calls["/shows/712"] == 1
            assert stub.calls["/v4/series/99/extended"] == 0
            assert not api.get("/catalog/" + movie + "/enrichment")["pending"]
            assert json.loads(service.cli("catalog", "enrich", movie)) == {"checked": 1, "queued": 2}
            eventually(lambda: not api.get("/catalog/" + movie + "/enrichment")["pending"])
            # Wrong IMDb and media type must not overwrite movie ratings.
            assert sql("SELECT state FROM source_record WHERE kind='movie' AND provider='omdb'") == "failed"
            for number in ("13", "14"):
                api.fetch("anime", {"tmdb": number})
            eventually(lambda: stub.calls["/api/edge/anime/790"] == 1)
            eventually(lambda: sql("SELECT count(*) FROM lookup_extra") == "0")
            assert stub.calls["/anime-list-mini.json"] == 1
            assert stub.calls["/api/edge/anime/791"] == stub.calls["/api/edge/anime/792"] == 0
            assert sql("SELECT external FROM source_record WHERE provider='kitsu' AND state='ready'") == "98/31/790"

        # New credentials can make a saved title eligible. Many page reads create one plan.
        sql("UPDATE provider_gate SET automatic=true WHERE provider='tvdb'")
        with ThreadPoolExecutor(4) as readers:
            list(readers.map(lambda _: api.get("/v1" + path), range(8)))
        assert sql("SELECT section FROM lookup_extra") == "tvdb"
        page, headers = http(url + path + "?tab=artwork", headers=visitor)
        assert b'data-enrich=' in page and "no-store" in headers["Cache-Control"]
        assert api.get(path + "/enrichment?lang=en-US")["pending"]
        service.env["HEYA_METADATA_ENABLED"] += ",tvdb"
        with service.run("worker"):
            eventually(lambda: not api.get(path + "/enrichment")["pending"])
            assert http(url + path, headers=visitor)[1]["Cache-Control"].startswith("public")
            before = stub.calls.copy()
            assert json.loads(service.cli("catalog", "enrich", uid))["queued"] == 0
            assert json.loads(service.cli("catalog", "enrich", movie))["queued"] == 0
            assert sql("SELECT count(*) FROM lookup_extra") == "0"
            assert stub.calls == before
        # A long backlog must not cause later records to lose their sections.
        sql("""INSERT INTO lookup_extra(entity_id,language,section,client_id)
            SELECT (SELECT entity_id FROM projection LIMIT 1),'en-US','queued-'||i,
                   (SELECT id FROM api_client WHERE name='heya-catalogue')
            FROM generate_series(1,501) i""")
        sql("INSERT INTO provider_gate(provider,automatic,interval_ms,slots) VALUES('trakt',true,1100,1)")
        assert json.loads(service.cli("catalog", "enrich", uid))["queued"] == 1
        assert json.loads(service.cli("catalog", "enrich", uid))["queued"] == 0
        # The set of supported sections is the bound on an explicit lookup.
        sections = ["detail", "musicbrainz", "apple", "deezer", "lastfm", "artwork",
                    "top_tracks", "similar", "discography", "listenbrainz", "wikidata"]
        api.post("/v1/lookups", intent("artist", {"deezer": "123"}, sections), 202)
        api.post("/v1/lookups", intent("artist", {"deezer": "123"}, ["made_up"]), 400)
    print("Enrichment · verified ID cascade, shared anime mappings, passive progress, cache and replay")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, sql), stub.serve() as origin:
        sql("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        run(service, lambda q: sql(q, "metadata"), stub)
