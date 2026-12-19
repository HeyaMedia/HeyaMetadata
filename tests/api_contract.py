"""Replay the metadata OpenAPI contract using disposable PostgreSQL and loopback fixtures.

Run python3 tests/api_contract.py after building heya-metadata.
"""

import json
from http.client import HTTPConnection
from urllib.parse import urlencode, urlsplit
from uuid import UUID, uuid4

from catalog import Stub, Service, eventually, postgres


class Wire:
    def __init__(self, base, spec, token):
        self.address = urlsplit(base).netloc
        self.token = token
        self.operations = {
            op["operationId"]: (method.upper(), path, op)
            for path, methods in spec["paths"].items()
            for method, op in methods.items()
        }

    def send(self, operation, status=200, *, path=None, query=None, headers=None, body=None, raw=None):
        method, template, op = self.operations[operation]
        url = template.format(**(path or {}))
        if query:
            url += "?" + urlencode(query)
        request_headers = {"Authorization": f"Bearer {self.token}", **(headers or {})}
        if body is not None:
            raw = json.dumps(body).encode()
            request_headers.setdefault("Content-Type", "application/json")
        connection = HTTPConnection(self.address, timeout=12)
        try:
            connection.request(method, url, body=raw, headers=request_headers)
            response = connection.getresponse()
            payload = response.read()
            assert response.status == status, (operation, response.status, payload[:200])
            contract = op["responses"][str(status)]
            for name, spec in contract["headers"].items():
                if spec.get("required"):
                    assert response.getheader(name) is not None, (operation, status, name)
            UUID(response.getheader("X-Request-Id"))
            assert response.getheader("Cache-Control") == "private, no-store"
            if status == 202:
                assert int(response.getheader("Retry-After")) >= 1
            if "content" not in contract:
                assert payload == b"", (operation, status)
                return None, response.headers
            assert response.getheader("Content-Type") == "application/json"
            data = json.loads(payload)
            if status >= 400:
                media = contract["content"]["application/json"]
                expected = ([media["example"]] if "example" in media else
                            [example["value"] for example in media["examples"].values()])
                assert data in expected, (operation, status, data, expected)
            return data, response.headers
        finally:
            connection.close()


def fixture(stub, body):
    kind, ids = body["kind"], body["ids"]
    title = f"Synthetic {kind}"
    if "tmdb_order" in ids:
        series, season, *episode = map(int, ids["tmdb_order"].split("/"))
        path = f"/3/tv/{series}/season/{season}"
        if episode:
            path += f"/episode/{episode[0]}"
            value = {"id": series * 100 + 11, "name": title, "season_number": season,
                     "episode_number": episode[0]}
        else:
            value = {"id": series * 100 + 10, "name": title, "season_number": season,
                     "episodes": [{"season_number": season, "episode_number": 1}]}
    elif "tmdb" in ids:
        parent = "tv" if kind == "anime" else kind
        identifier = int(ids["tmdb"])
        path = f"/3/{parent}/{identifier}"
        value = {"id": identifier, "title": title, "name": title}
        if parent in ("movie", "tv"):
            value["genres"] = [{"id": 18, "name": "Drama"}]
            value["production_companies"] = [{"id": 18, "name": "Example Studio"}]
        if parent == "tv":
            value["networks"] = [{"id": 18, "name": "Example TV"}]
            value["seasons"] = [{"season_number": 1}]
        if "imdb" in ids:
            value["imdb_id"] = ids["imdb"]
    elif "musicbrainz" in ids:
        path = f"/ws/2/{kind.replace('_', '-')}/{ids['musicbrainz']}"
        value = {"id": ids["musicbrainz"], "name": title, "title": title,
                 "genres": [{"name": "Synth-pop"}]}
    elif "apple" in ids:
        path = "/lookup"
        value = {"results": [{"wrapperType": "collection", "collectionId": int(ids["apple"]),
                              "collectionName": title}]}
    elif "openopus" in ids:
        path = f"/work/detail/{ids['openopus']}.json"
        value = {"status": {"success": "true"}, "work": {"id": ids["openopus"], "title": title}}
    else:
        raise AssertionError(body)
    stub.routes[path] = value
    return path, title


def validations(api, other, missing):
    api.send("search", 401, query={"q": "synthetic"}, headers={"Authorization": ""})
    for query in [{"q": ""}, {"q": "\0"}, {"q": "x", "language": "zz-ZZ"}, {"q": "x", "limit": 101}]:
        api.send("search", 400, query=query)
    for query in [{"offset": 100001}, {"order": "\0"}]:
        api.send("catalogLinks", 400, path={"id": missing}, query=query)
    api.send("catalogDetail", 400, path={"id": "invalid"})
    api.send("getMovie", 400, path={"id": -1})
    api.send("getMovie", 400, path={"id": "invalid"})
    api.send("catalogChanges", 400, query={"after": 1})
    api.send("catalogChanges", 409, query={"stream_id": missing})
    api.send("lookupCompletions", 409, query={"stream_id": other.send("lookupCompletions")[0]["stream_id"]})
    api.send("catalogBatch", 400, body={"items": []})
    for evidence in [
        {"kind": "movie", "ids": {" ": "603", "tmdb": "603"}},
        {"kind": "movie", "ids": {"tmdb": "603"}, "query": " "},
        {"kind": "movie", "ids": {"tmdb": "603"}, "query": "x" * 257},
    ]:
        api.send("discover", 400, body=evidence)
        api.send("submitLookup", 400, body={"key": str(uuid4()), "evidence": evidence})
    for body in [
        {"kind": "video"},
        {"kind": "movie", "ids": {"tmdb": "\0"}},
        {"kind": "movie", "ids": {"tmdb": 603}},
        {"kind": "movie", "query": "Synthetic", "unknown": True},
        {"kind": "anime_episode", "ids": {"tmdb_order": "100565/1/0"}},
        {"kind": "anime_season", "ids": {"tmdb_order": "100565/1/1"}},
    ]:
        api.send("discover", 400, body=body)
    api.send("discover", 400, headers={"Content-Type": "application/json"}, raw=b"{")
    api.send("discover", 415, raw=b"{}")
    api.send("discover", 413, headers={"Content-Type": "application/json"}, raw=b"x" * (2**21 + 1))


def ready(api, receipt):
    def terminal():
        progress = api.send("requestStatus", path={"request_id": receipt})[0]
        return None if progress["state"] in ("queued", "running") else progress

    progress = eventually(terminal)
    assert progress["state"] == "ready", (receipt, progress)
    return progress


def selection_and_artist_section(api, other, stub, ids, instructions):
    stub.routes["/3/search/movie"] = {"results": [{"id": 603, "title": "Synthetic movie"}]}
    evidence = {"kind": "movie", "query": "Synthetic movie", "upstream": True}
    decision, _ = api.send("discover", 202, body=evidence)
    ready(api, decision["request_id"])
    decision, _ = api.send("discover", body=evidence)
    assert decision["state"] == "needs_selection"
    hit = decision["candidates"][0]
    assert hit["id"] is None
    selection = {"candidate": hit["candidate"]}
    other.send("resolveCandidate", 404, body=selection)
    assert api.send("resolveCandidate", body=selection)[0] == {
        "state": "resolved", "entity_id": ids["movie"]
    }

    artist_mbid = instructions["artist"]["ids"]["musicbrainz"]
    group_mbid = instructions["release_group"]["ids"]["musicbrainz"]

    def groups(params):
        assert params["artist"] == [artist_mbid] and params["offset"] == ["0"]
        return {
            "release-group-count": 1, "release-group-offset": 0,
            "release-groups": [{
                "id": group_mbid, "title": "Synthetic release_group",
                "artist-credit": [{"artist": {"id": artist_mbid, "name": "Synthetic artist"}}],
            }],
        }

    stub.routes["/ws/2/release-group"] = groups
    artist = {"id": ids["artist"]}
    api.send("catalogEnsure", 400, path=artist, query={"section": "release_groups:100"})
    queued, _ = api.send("catalogEnsure", 202, path=artist, query={"section": "release_groups"})
    ready(api, queued["request_id"])
    links, _ = api.send("catalogLinks", path=artist, query={"relation": "release_group"})
    assert [link["entity_id"] for link in links["links"]] == [ids["release_group"]]
    edition, _ = api.send("catalogDetail", path=artist)
    assert edition["record"]["metrics"]["musicbrainz.release_groups.through"] == 1
    assert edition["record"]["metrics"]["musicbrainz.release_groups.total"] == 1
    api.send("catalogEnsure", 400, path=artist, query={"section": "release_groups:100"})
    assert stub.calls["/3/search/movie"] == stub.calls["/ws/2/release-group"] == 1


def run(service, sql, stub):
    service.cli("migrate")
    sql("UPDATE provider_gate SET interval_ms=15", "metadata")
    cli_spec = json.loads(service.cli("openapi"))
    examples = cli_spec["paths"]["/v1/discoveries"]["post"]["requestBody"]["content"]["application/json"]["examples"]
    edition_samples = cli_spec["paths"]["/v1/catalog/{id}"]["get"]["responses"]["200"]["content"]["application/json"]["examples"]
    assert len(examples) == 14 and set(examples) == set(edition_samples)
    instructions = {kind: item["value"] for kind, item in examples.items()}
    fixtures = {kind: fixture(stub, evidence) for kind, evidence in instructions.items()}

    first = service.cli("client", "add", "contract-a").strip()
    second = service.cli("client", "add", "contract-b").strip()
    missing = str(uuid4())
    with service.run("serve") as url:
        conn = HTTPConnection(urlsplit(url).netloc, timeout=12)
        try:
            conn.request("GET", "/openapi.json")
            spec = json.loads(conn.getresponse().read())
        finally:
            conn.close()
        assert spec == cli_spec
        api, other = Wire(url, spec, first), Wire(url, spec, second)
        validations(api, other, missing)
        pending = {}
        for kind, evidence in instructions.items():
            decision, headers = api.send("discover", 202, body=evidence)
            receipt = decision["request_id"]
            assert decision == {"state": "pending", "request_id": receipt}
            assert headers["Location"] == f"/v1/requests/{receipt}"
            intent = {"key": str(uuid4()), "evidence": evidence}
            lookup, headers = api.send("submitLookup", 202, body=intent)
            request = lookup["request_id"]
            assert lookup == {"state": "pending", "request_id": request}
            assert headers["Location"] == f"/v1/lookups/{request}"
            assert api.send("submitLookup", 202, body=intent)[0] == lookup
            pending[kind] = (receipt, request)
        receipt, request = pending["movie"]
        other.send("requestStatus", 404, path={"request_id": receipt})
        other.send("lookupStatus", 404, path={"request_id": request})
        api.send("requestStatus", 404, path={"request_id": request})
        api.send("lookupStatus", 404, path={"request_id": receipt})
        shortcut, _ = api.send("ensureMovie", 202, path={"id": 603})
        assert shortcut == {"request_id": receipt}
        assert not stub.calls

        with service.run("worker"):
            ids = {}
            for kind, (receipt, request) in pending.items():
                progress = ready(api, receipt)
                entity = progress["entity_id"]
                ids[kind] = entity
                assert api.send("lookupStatus", path={"request_id": request})[0] == {
                    "state": "ready", "request_id": request, "entity_id": entity
                }
                assert api.send("discover", body=instructions[kind])[0] == {
                    "state": "resolved", "entity_id": entity
                }
                detail, headers = api.send("catalogDetail", path={"id": entity})
                # Every kind resolves to the same owner across all entry points.
                assert json.loads(service.cli("catalog", "get", entity)) == detail
                again = {"key": str(uuid4()), "evidence": instructions[kind]}
                lookup = api.send("submitLookup", body=again)[0]
                assert lookup["state"] == "ready" and lookup["entity_id"] == entity, kind
                assert api.send("catalogEnsure", path={"id": entity})[0]["entity_id"] == entity, kind
                mbid = instructions[kind]["ids"].get("musicbrainz")
                if mbid:
                    assert api.send("catalogEnsure", path={"id": mbid})[0]["entity_id"] == entity
                record = detail["record"]
                fields = edition_samples[kind]["value"]["record"]
                assert set(record) == set(fields), (kind, record.keys() ^ fields.keys())
                assert record["id"] == entity and record["detail"]["kind"] == kind
                assert record["title"] == fixtures[kind][1]
                assert record["ids"].items() >= instructions[kind]["ids"].items()
                assert headers["X-Heya-Freshness"] == "fresh", kind
                assert ("data" in record["detail"]) == (kind != "collection")
                if kind != "collection":
                    assert record["detail"]["data"].keys() <= fields["detail"]["data"].keys()
                sources, _ = api.send("catalogSources", path={"id": entity})
                assert sources["result"] == detail and sources["sources"][0]["fresh"], kind
                no_body, cached = api.send(
                    "catalogDetail", 304, path={"id": entity},
                    headers={"If-None-Match": '"other"', "if-none-match": "W/" + headers["ETag"]},
                )
                assert no_body is None and cached["ETag"] == headers["ETag"]

            assert len(set(ids.values())) == 14
            api.send("genres", 401, headers={"Authorization": ""})
            api.send("genres", 400, query={"group": "unknown"})
            screen, _ = api.send("genres")
            assert [row["name"] for row in screen["items"]] == ["Drama"], screen
            music, _ = api.send("genres", query={"group": "music"})
            assert music["items"] == [{"name": "Synth-pop", "titles": 2}], music
            albums, _ = api.send("genreTitles", query={"genre": "synth-pop", "group": "music"})
            assert {row["id"] for row in albums["items"]} == {ids["artist"], ids["release_group"]}
            api.send("studioSearch", 400, query={"q": "x"})
            api.send("studioTitles", 404, path={"kind": "company", "id": "999"})
            genres, _ = api.send("genres", query={"group": "movies", "limit": 1})
            assert genres == {"items": [{"name": "Drama", "titles": 1}], "next": None}, genres
            titles, _ = api.send("genreTitles", query={"genre": "dRaMa", "group": "movies"})
            assert [row["id"] for row in titles["items"]] == [ids["movie"]]
            studios, _ = api.send("studioSearch", query={"q": "Example", "limit": 1})
            assert studios["next"] == 1, studios
            second_page, _ = api.send("studioSearch", query={"offset": 1})
            assert second_page["items"][0]["kind"] != studios["items"][0]["kind"]
            company, _ = api.send("studioTitles", path={"kind": "company", "id": "18"})
            assert {row["id"] for row in company["items"]} == {ids["movie"],ids["tv"],ids["anime"]}, company
            page, _ = api.send("lookupCompletions")
            assert {v["result"]["entity_id"] for v in page["completions"]} == set(ids.values())
            assert page["head"] == page["next"] == 14
            movie, _ = api.send("ensureMovie", path={"id": 603})
            saved_movie, headers = api.send("getMovie", path={"id": 603})
            assert movie == saved_movie and movie["movie"]["title"] == fixtures["movie"][1]
            api.send("getMovie", 304, path={"id": 603}, headers={"If-None-Match": headers["ETag"]})
            links, _ = api.send("catalogLinks", path={"id": ids["anime_season"]}, query={"relation": "episode"})
            assert links["links"][0]["entity_id"] == ids["anime_episode"]
            assert links["links"][0]["target"] == {
                "kind": "anime_episode", "scheme": "tmdb_order", "value": "100565/1/1"
            }
            hits, _ = api.send("discover", body={"kind": "movie", "query": fixtures["movie"][1]})
            assert hits["state"] == "needs_selection"
            hit = hits["candidates"][0]
            assert hit["id"] == ids["movie"] and hit["candidate"] is None
            intent = {
                "key": str(uuid4()), "evidence": {"kind": "movie"}, "entity_id": hit["id"]
            }
            chosen, headers = api.send("submitLookup", body=intent)
            assert chosen["entity_id"] == hit["id"] and headers["Location"] == f"/v1/catalog/{hit['id']}"
            api.send("submitLookup", 409, body={**intent, "evidence": {"kind": "collection"}})
            assert dict(stub.calls) == {path: 1 for path, _ in fixtures.values()}
            selection_and_artist_section(api, other, stub, ids, instructions)

            # A TMDB find returns TV results for both namespaces. Keep the requested kind.
            stub.routes["/3/find/tt8080808"] = {"tv_results": [{"id": 555, "name": "Choice"}]}
            evidence = {"kind": "anime", "ids": {"imdb": "tt8080808"}}
            pending, _ = api.send("discover", 202, body=evidence)
            ready(api, pending["request_id"])
            choices = api.send("discover", body=evidence)[0]
            saved = api.send("submitLookup", body={"key": str(uuid4()), "evidence": evidence})[0]
            assert saved["state"] == choices["state"] == "needs_selection"
            assert saved["candidates"] == choices["candidates"]
            assert saved["candidates"][0]["kind"] == "anime"
            assert stub.calls["/3/find/tt8080808"] == 1
    print("API contract · CLI and HTTP parity, 14 kinds, 14 completions, ETags, selection and artist release groups")


if __name__ == "__main__":
    provider = Stub()
    with postgres() as (base, sql), provider.serve() as origin:
        sql("CREATE DATABASE metadata")
        run(Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin), sql, provider)
