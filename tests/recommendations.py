"""Only local API reads, exact provider identity and multi-seed aggregation."""
from uuid import uuid4
from pathlib import Path
import tempfile
import json
from catalog import Api, Service, Stub, postgres
from acceptance import http


def anime_recommendations(service, sql, stub, api):
    stub.routes["/3/tv/95479"] = {
        "id": 95479, "name": "JUJUTSU KAISEN", "external_ids": {"tvdb_id": 99},
        "recommendations": {"results": [{"id": 64710, "name": "Noragami", "media_type": "tv"}]},
    }
    series = api.fetch("anime", {"tmdb": "95479"})
    path = "/v1/catalog/" + series
    requests = stub.calls.copy()
    # Three separately observed cours recommend one AniList title.
    for seq, (rank, score) in enumerate([(6, 36), (12, 23), (6, 433)]):
        facts = {"links": [{"title": "Noragami", "relation": "recommendation",
                            "position": rank, "score": score,
                            "target": {"kind": "anime", "scheme": "anilist", "value": "20447"}}]}
        sql(f"""INSERT INTO imported_source(entity_id,provider,external,facts)
                VALUES ('{series}','anilist','cour{seq}','{json.dumps(facts)}')""", "metadata")
    service.cli("catalog", "rebuild", series)
    # Exact repeated IDs collapse without the optional mapping file. A name
    # alone cannot join two distinct provider references.
    assert api.get(path + "/similar")["total"] == 2
    with tempfile.TemporaryDirectory() as work:
        mapping = Path(work) / "anime-list-mini.json"
        mapping.write_text(json.dumps([
            {"tvdb_id": 99, "type": "TV", "anidb_id": 31, "season": {"tvdb": 1}},
            {"type": "TV", "anilist_id": 20447, "themoviedb_id": {"tv": 64710}},
            {"tvdb_id": 99, "type": "MOVIE", "anidb_id": 32, "season": {"tvdb": 0},
             "anilist_id": 1001, "themoviedb_id": {"movie": [321]}},
            {"tvdb_id": 99, "type": "SPECIAL", "anidb_id": 33, "season": {"tvdb": 0},
             "anilist_id": 1002},
        ]))
        service.cli("catalog", "anime-lists", "--file", str(mapping), series)
    edition = api.get(path)
    assert edition["record"]["counts"]["recommendation"] == 1
    links = api.get(path + "/links?relation=recommendation&limit=1")
    assert links["next"] is None and len(links["links"]) == 1
    assert len(links["links"][0]["recommendation_sources"]) == 2
    similar = api.get(path + "/similar")
    assert similar == api.post("/v1/recommendations", {"seeds": [series], "kinds": ["anime"]})
    assert similar["total"] == 1
    item = similar["items"][0]
    assert item["title"] == "Noragami" and item["provider_count"] == 2
    assert {(e["provider"], e["rank"], e["target"]["value"], e["score"]) for e in item["because"]} == {
        ("tmdb", 1, "64710", None), ("anilist", 6, "20447", 433)}
    page = http(api.base + "/catalog/" + series)[0].decode()
    assert page.count("<b>Noragami</b>") == 1 and "AniList #6" in page and "TMDB #1" in page
    service.cli("catalog", "rebuild", series)
    assert edition == api.get(path)

    # Sharing a TVDB series with the seed must not erase a film or special.
    facts = {"links": [
        {"title": name, "relation": "recommendation",
         "target": {"kind": "anime", "scheme": "anilist", "value": key}}
        for name, key in [("Film", "1001"), ("Special", "1002")]
    ]}
    sql(f"""INSERT INTO imported_source(entity_id,provider,external,facts)
            VALUES ('{series}','anilist','related','{json.dumps(facts)}')""", "metadata")
    service.cli("catalog", "rebuild", series)
    by_title = {item["title"]: item["target"] for item in api.get(path + "/similar")["items"]}
    assert len(by_title) == 3
    assert by_title["Film"] == {"kind": "movie", "scheme": "tmdb", "value": "321"}
    assert by_title["Special"] == {"kind": "anime", "scheme": "anilist", "value": "1002"}
    assert stub.calls == requests


def run(service, sql, stub):
    service.cli("migrate")
    sql("update provider_gate set interval_ms=10", "metadata")
    token = service.cli("client", "add", "recommendations").strip()
    first, second, suggested, other = (str(uuid4()) for _ in range(4))
    for mbid in (first, second):
        stub.routes["/ws/2/artist/" + mbid] = {"id": mbid, "name": "Seed " + mbid[:5]}
    stub.routes["/similar-artists/json"] = lambda q: [
        {"reference_mbid": q["artist_mbids"][0], "artist_mbid": suggested, "name": "Related", "score": 411},
        {"reference_mbid": q["artist_mbids"][0], "artist_mbid": other, "name": "Related", "score": 9},
    ]
    stub.routes["/2.0/"] = {"similarartists": {"artist": [
        {"mbid": suggested, "name": "Related", "match": "0.91"},
        {"name": "Related", "url": "https://www.last.fm/music/Related", "match": "0.5"},
    ]}}
    for n in (71,72):
        stub.routes[f"/3/movie/{n}"] = {"id": n, "title": f"Movie {n}",
            "recommendations": {"results": [{"id":73,"title":"Shared"}]},
            "similar": {"results": [{"id":73,"title":"Shared"},{"id":74,"title":"Other"}]}}
    with service.run("serve", local_catalog=True) as url, service.run("worker"):
        api = Api(url, token)
        a, b = [api.fetch("artist", {"musicbrainz": x}) for x in (first, second)]
        for seed in [a,b]:
            api.wait(api.post(f"/v1/catalog/{seed}/ensure?section=listenbrainz", {}, 202))
        api.wait(api.post(f"/v1/catalog/{a}/ensure?section=lastfm_similar", {}, 202))
        movies = [api.fetch("movie", {"tmdb": str(i)}) for i in (71,72)]
        calls = stub.calls.copy()
        path = "/v1/recommendations"
        api.send(path, {"seeds": [a]}, code=401, headers={"Authorization":""})
        for payload in [dict(seeds=[]),dict(seeds=[a]*51),dict(seeds=[a],limit=101),dict(seeds=[a],kinds=["bogus"])]:
            api.post(path, payload, 400)
        api.get("/v1/artists/"+movies[0]+"/connections",code=404)
        api.get("/v1/catalog/"+a+"/similar?limit=0",code=400)
        single = api.get("/v1/catalog/"+a+"/similar")
        assert single["total"] == 3, single
        result = api.post(path, {"seeds":[a,b,a],"kinds":["artist"]})
        top = result["items"][0]
        assert top["provider_count"] == 2 and top["seed_count"] == 2 and len(top["because"])==3, result
        assert set(r["score"] for r in top["because"]) == {411,0.91}
        assert all(r["direction"]=="outgoing" for r in top["because"])
        assert len({r["id"] for r in result["items"]})==3 and result["items"][-1]["id"] is None
        assert api.post(path, {"seeds":[a,b],"exclude":[top["id"]],"limit":1})["items"][0]["id"] != top["id"]
        assert api.post(path, {"seeds":[a,b],"kinds":["anime"]})["total"] == 0
        screen = api.post(path, {"seeds":movies})
        assert screen["total"] == 2 and screen["items"][0]["provider_count"] == 1
        assert {e["relation"] for e in screen["items"][0]["because"]}=={"recommendation","similar"}
        graph = api.get("/v1/artists/"+a+"/connections")
        assert len([n for n in graph["nodes"] if n["id"]==top["id"]])==1
        assert all(n["ambiguous"] for n in graph["nodes"])
        page = http(url+"/catalog/"+a)[0].decode()
        assert "Last.fm #1" in page and "ListenBrainz #1" in page
        assert calls == stub.calls
        anime_recommendations(service, sql, stub, api)
    print("Recommendations · distinct seeds, excluded IDs, same-name artists, unresolved references, score evidence, read-only API")


if __name__ == "__main__":
    stub=Stub()
    with postgres() as (base, sql), stub.serve() as origin:
        sql("CREATE DATABASE metadata")
        run(Service("heya-metadata",base+"/metadata",HEYA_METADATA_FIXTURE_ORIGIN=origin),sql,stub)
