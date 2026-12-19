"""Read-only search checks with synthetic publications and an empty PG catalog."""
import json
import re
import tempfile
from urllib.parse import urlencode

from acceptance import eventually, http
from catalog import Api, Service, Stub
from musicbrainz import uid
from previews import PNG


def seeded(base, sql, settings, query):
    sql("CREATE DATABASE search_seed")
    query("CREATE DATABASE search_seed")
    env = dict(settings, HEYA_METADATA_CLICKHOUSE_DATABASE="search_seed",
               HEYA_METADATA_CATALOG_STORAGE="clickhouse")
    service = Service("heya-metadata", base + "/search_seed", **env)
    service.cli("migrate")
    service.cli("archive", "enable")
    token = service.cli("client", "add", "search-seed").strip()
    stub = Stub()
    stub.routes["/3/movie/11"] = dict(id=11, title="Field Day", original_language="en")
    stub.routes["/3/movie/12"] = dict(id=12, title="Field Trip", original_language="en",
                                    credits=dict(cast=[dict(id=100, name="Featured Actor", order=1, character="Host")]))
    with stub.serve() as origin:
        service.env["HEYA_METADATA_FIXTURE_ORIGIN"] = origin
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            first = api.fetch("movie", {"tmdb": "11"})
            second = api.fetch("movie", {"tmdb": "12"})

        def report(*args):
            return json.loads(service.cli("catalog", "coverage", *args))

        assert sql("SELECT count(*) FROM projection WHERE body ? 'title'", "search_seed") == "0"
        assert json.loads(service.cli("catalog", "reindex-names")) == 0
        totals = [dict(domain="movie", kind="movie", total=2, with_detail=2)]
        assert report()["entities"] == totals and report("--domain", "movie")["entities"] == totals
        assert report("--id", first)["entities"][0]["with_detail"] == 1
        plan = json.loads(service.cli("catalog", "coverage-plan", "--id", first,
                                      "--limit", "10", "--provider", "fanart"))
        assert plan["entries"][0]["id"] == first and plan["entries"][0]["gap"] == "artwork"
        with service.run("serve") as host:
            api = Api(host, token)
            assert [r["id"] for r in api.get("/v1/search?q=field")] == [first, second]
            ranked = api.post("/v1/discoveries", dict(kind="movie", query="Field", hints={"cast": "Featured Actor"}))
            assert ranked["candidates"][0]["id"] == second, ranked
            jobs = api.get("/stats/activity")["jobs"]
            assert {job["title"] for job in jobs} == {"Field Day", "Field Trip"}, jobs
            public = api.get("/stats/activity", headers={"Host": "invalid.example"})["jobs"]
            assert all(job["entity_id"] is None and job["title"] is None and "language" not in job for job in public)


def coverage_pages(service, sql, insert):
    # One album is both an artist's linked member and a root on the next
    # page. The entity count must stay unique. Each owner keeps its gaps.
    docs = []
    for key in range(501, 567):
        kind = "artist" if key < 566 else "release_group"
        links = [] if key != 501 else [
            dict(relation="release_group", title="Shared", entity_id=uid(566),
                 target=dict(kind="release_group", scheme="musicbrainz", value=uid(900)))]
        docs.append(dict(token=uid(1000 + key), entity_id=uid(key), language="und",
                         revision=1, version=1, kind=kind, names=[], localized="{}",
                         body=json.dumps(dict(title=str(key), detail=dict(kind=kind, data={}), artwork=[])),
                         links=json.dumps(links)))
    keys = ",".join(f"('{row['entity_id']}','{row['kind']}')" for row in docs)
    sql(f"""INSERT INTO entity (id,kind) VALUES {keys};
            INSERT INTO projection(entity_id,language,revision,body,links,names)
                SELECT id,'und',1,'{{}}','[]','{{}}' FROM entity;
            INSERT INTO claim(kind,scheme,value,entity_id) VALUES ('release_group','musicbrainz','{uid(900)}','{uid(566)}');
            INSERT INTO dependency(source,target) VALUES ('{uid(501)}','{uid(566)}')""", "search_test")
    insert("heya_catalog_docs", docs)
    insert("heya_visible", [{key: row[key] for key in ("token", "entity_id", "language", "version")}
                            for row in docs])
    report = json.loads(service.cli("catalog", "coverage", "--domain", "music", "--offset", "63", "--limit", "2"))
    assert {row["kind"]: row["with_detail"] for row in report["entities"]} == {"artist": 65, "release_group": 1}
    art = next(row for row in report["gaps"] if row["gap"] == "artwork")
    assert art["total"] == 65 and art["next_offset"] is None
    assert [row["id"] for row in art["items"]] == [uid(564), uid(565)]


def card(html, artist):
    return html.split('class="tile" href="/catalog/' + uid(artist) + '"', 1)[1].split('</a>', 1)[0]


def artist_previews(base, env):
    stub = Stub()
    with stub.serve() as origin, tempfile.TemporaryDirectory() as cache:
        server = Service("heya-metadata", base + "/search_test", **env,
                         HEYA_METADATA_FIXTURE_ORIGIN=origin, HEYA_METADATA_IMAGE_CACHE_DIR=cache)
        with server.run("serve") as host:
            page = http(host + "/catalog?group=music")[0].decode()
            portrait = card(page, 22)
            assert "Artist image from Deezer" in portrait and 'data-cover=' in portrait
            assert "Release cover from Cover Art Archive" in card(page, 26)  # conflicting IDs
            assert "Deezer" not in card(page, 21)  # retired URL and unpublished replacement
            assert "<img" not in card(page, 29)  # only a future credit
            assert not stub.calls and "api.deezer.com" not in page
            image, cover = re.findall(r'(?:src|data-cover)="(/images/v1/[a-f0-9]{64}\.webp)"', portrait)
            stub.routes["/preview"] = 404, b""
            for _ in range(2):
                assert "max-age=300" in http(host + image, 404)[1]["Cache-Control"]
            stub.routes["/preview"] = 200, PNG
            for expected in ["miss", "hit"]:
                data, headers = http(host + cover)
                assert data[8:12] == b"WEBP" and headers["X-Heya-Image-Cache"] == expected
            assert stub.calls == {"/preview": 2}, stub.calls


def run(base, sql, settings, query):
    sql("CREATE DATABASE search_test")
    query("CREATE DATABASE search_test")
    env = dict(settings, HEYA_METADATA_CLICKHOUSE_DATABASE="search_test",
               HEYA_METADATA_CATALOG_STORAGE="clickhouse", HEYA_METADATA_MUSICBRAINZ_READ="true")
    service = Service("heya-metadata", base + "/search_test", **env)
    service.cli("migrate")
    service.cli("archive", "enable")
    token = service.cli("client", "add", "search").strip()

    def insert(table, rows):
        query(f"INSERT INTO search_test.{table} FORMAT JSONEachRow\n" +
              "\n".join(json.dumps(row) for row in rows))

    def mb(batch, key, kind, name, alias="", date="", credits=(), album_group=None, deezer=()):
        urls = [{"target-type": "url", "type": "free streaming",
                 "url": {"resource": f"https://www.deezer.com/artist/{n}"}} for n in deezer]
        return dict(batch=uid(batch), sequence=batch, kind=kind, mbid=uid(key),
                    date=date, title=name, search_text=(name + "\n" + alias).lower(),
                    credits=list(map(uid, credits)), album_group=uid(album_group) if album_group else None,
                    description="An artist" if kind == "artist" else "",
                    body=json.dumps({"id": uid(key), "name": name, "hidden": "internal", "relations": urls}))

    insert("heya_musicbrainz", [
        mb(1, 21, "artist", "Former", "Oldest alias", deezer=(91,)),
        mb(1, 22, "artist", "Café North", "Nordlys", deezer=(92,)),
        mb(1, 23, "release-group", "North Star", date="2020-06-01", credits=(21,)),
        mb(1, 24, "recording", "夜"),
        mb(1, 25, "work", "North Sky"),
        mb(1, 26, "artist", "Two Acts", deezer=(93, 94)),
        mb(1, 27, "artist", "Two Acts", deezer=(95,)),
        mb(1, 28, "artist", "Future Artist", "Dr. Peacock"),
        mb(1, 29, "artist", "Upcoming"),
        mb(1, 30, "label", "North Press"),
        mb(1, 41, "release-group", "Debut", date="2021", credits=(22,)),
        mb(1, 42, "release", "Anniversary Edition", date="2024-01-03", album_group=41),
        mb(1, 43, "release", "Next Edition", date="2999-01-01", album_group=41),
        mb(1, 44, "release-group", "Scheduled Debut", date="2999-01", credits=(28, 29)),
        mb(1, 45, "release-group", "Festival", date="2020", credits=(26, 27)),
        mb(1, 46, "release-group", "Changed Credit", date="2025", credits=(21,)),
        mb(2, 21, "artist", "Middle", "Old alias"),
        mb(3, 21, "artist", "North", "New alias"),
        mb(3, 46, "release-group", "Changed Credit", date="2025", credits=(28,)),
        mb(4, 21, "artist", "Uncommitted", "Staged alias", deezer=(96,)),
        mb(4, 46, "release-group", "Changed Credit", date="2026", credits=(21,)),
    ])
    manifest = dict(version=3, checkpoint=dict(snapshot=1, sequence=3,
                    kinds=["artist", "release-group", "release", "recording", "work", "label"]),
                    batches=[dict(id=uid(i), sequence=i, delta=i > 1, records=(16, 1, 2)[i - 1])
                             for i in range(1, 4)], gaps={}, retired={})
    insert("heya_mb_head", [dict(id=1, version=3, manifest=json.dumps(manifest))])

    # Warm the release-date order before the first visitor. Serving the
    # same publication in a separate process must reuse the completed build.
    markers = "SELECT total FROM search_test.heya_mb_artist_rank_v2 WHERE marker=1"
    with service.run("worker"):
        eventually(lambda: query("EXISTS TABLE search_test.heya_mb_artist_rank_v2") == "1"
                   and query(markers) == "6")
    assert query(f"SELECT cover_group FROM search_test.heya_mb_artist_rank_v2 WHERE mbid='{uid(22)}'") == uid(41)
    assert query(f"SELECT cover_group FROM search_test.heya_mb_artist_rank_v2 WHERE mbid='{uid(28)}'") == uid(46)

    def saved(key, kind, title, year, genre, provider, external, version=1):
        links = [] if provider != "tmdb" else [
            dict(relation="studio", title="Polar Pictures", target=dict(kind="company", scheme="tmdb", value="12"))]
        names = [title.lower(), title.lower().replace(" ", "")]
        localized = {}
        if kind == "movie":
            localized = {"da-DK": {"title": {"value": "Nordlys", "source": "tmdb"}}}
            names.append("nordlys")
        return dict(token=uid(key * 100 + version), entity_id=uid(key), language="en-US", kind=kind,
                    title=title, date=year, revision=version, version=version, names=names,
                    search_text="\n".join([*names, uid(key), external]), providers=[provider], genres=[genre],
                    mbid=external if provider == "musicbrainz" else None,
                    links=json.dumps(links), localized=json.dumps(localized),
                    body=json.dumps(dict(title=title, genres=[genre], artwork=[], ratings=[], overview="Overview")))

    docs = [
        saved(31, "artist", "North", "2001", "Rock", "musicbrainz", uid(21)),
        saved(32, "movie", "Forgotten", "1999", "Drama", "tmdb", "9901"),
        saved(32, "movie", "North Sea", "2003", "Drama", "tmdb", "9901", version=2),
        saved(33, "tv", "North River", "2005", "Drama", "tmdb", "9902"),
        saved(34, "release_group", "Northern Rain", "2010", "Rock", "deezer", "99"),
        saved(35, "tv", "Never visible", "2020", "Mystery", "tmdb", "88"),
        saved(36, "artist", "Local Artist", "2006", "Pop", "deezer", "123"),
        saved(37, "release", "Local Edition", "2022-05-01", "Pop", "deezer", "124"),
    ]
    docs[0]["links"] = json.dumps([
        dict(relation="release_group", date="2023-08-03"),
        dict(relation="store_release", date="2999-01-01"),
    ])
    docs[6]["links"] = json.dumps([dict(relation="store_release", date="2020")])
    docs[7]["links"] = json.dumps([dict(relation="artist_credit", entity_id=uid(36))])
    insert("heya_catalog_docs", docs)
    insert("heya_visible", [{key: doc[key] for key in ("token", "entity_id", "language", "version")}
                            for doc in docs if doc["entity_id"] != uid(35)])
    artist_previews(base, env)
    for table in ("heya_catalog", "heya_musicbrainz"):
        plan = query(f"EXPLAIN indexes=1 SELECT title FROM search_test.{table} WHERE hasAllTokens(search_text,'north') "
                     "AND position(search_text,'north')>0 SETTINGS use_skip_indexes_on_data_read=0")
        assert "Name: ft" in plan, plan

    with service.run("serve") as host:
        api = Api(host, token)

        def search(q, **params):
            return api.get("/v1/search?" + urlencode(dict(q=q, **params)))

        def page(path):
            return http(host + path)[0].decode()

        for term in ("Oldest alias", "Old alias", "Staged alias", "Former", "Middle", "Forgotten",
                     "Never visible", "Uncommitted", "internal", "rth north", "%_", "990"):
            assert search(term) == [], term
        hits = search("NORTH")
        assert len(hits) == 7, hits
        assert hits[0]["id"] == uid(31) and hits[0]["musicbrainz"] == uid(21)
        assert not any(hit["id"] in (uid(21), uid(23), uid(25)) for hit in hits)
        assert all(set(hit) <= {"id", "kind", "date", "title", "candidate", "musicbrainz"} for hit in hits)
        assert hits == json.loads(service.cli("catalog", "search", "NORTH"))
        assert hits == sum((search("north", limit=2, offset=i) for i in range(0, 7, 2)), [])
        linked = search("new alias")[0]
        assert linked["musicbrainz"] == uid(21) and linked["id"] == uid(31)
        assert search("nordlys", kind="artist")[0]["title"] == "Café North"
        assert search("café")[0]["id"] == uid(22)
        assert search("夜")[0]["musicbrainz"] == uid(24)
        assert search(uid(25))[0]["kind"] == "work"
        assert search("north", kind="release_group", year=2020)[0]["musicbrainz"] == uid(23)
        assert search("north", kind="movie", language="da")[0]["title"] == "Nordlys"
        assert search("north-sea")[0]["id"] == uid(32)
        assert search("9901")[0]["id"] == uid(32)
        assert search(uid(33))[0]["id"] == uid(33)
        assert api.post("/v1/discoveries", {"kind": "artist", "query": "Café"})["state"] == "no_match"
        assert "North River" in page("/catalog?group=tv&q=north")
        assert "North Sea" in page("/catalog?provider=tmdb&genre=drama")
        assert "North Sea" in page("/catalog/tiles?group=movies&q=north")
        rendered = page("/catalog?q=north")
        # Browser search is scoped to top-level records. The API can still
        # search releases, recordings and works, as verified above.
        assert "North Star" not in rendered and "mb-results" not in rendered
        assert '/catalog/' + uid(30) not in rendered
        assert 'Northern Rain' not in rendered
        assert 'North Sea' in rendered and 'North River' in rendered
        assert '/catalog/' + uid(21) in rendered and '/catalog/' + uid(31) not in rendered
        alias = page("/catalog?q=new+alias")
        assert 'href="/catalog/' + uid(21) in alias and "North" in alias
        suggestions = api.get("/catalog/suggest?q=north")["results"]
        assert sum(hit["title"] == "North" for hit in suggestions) == 1, suggestions
        assert any(hit["href"] == "/catalog/" + uid(21) for hit in suggestions)
        assert not any(hit["href"] == "/catalog/" + uid(23) for hit in suggestions)
        same = api.get("/catalog/suggest?q=Two+Acts")["results"]
        assert {hit["href"] for hit in same} == {"/catalog/" + uid(k) for k in (26, 27)}
        assert api.get("/catalog/suggest?q=Local+Artist")["results"][0]["href"] == "/catalog/" + uid(36)
        music = page("/catalog?group=music")
        assert query(markers) == "6"

        def tiles(body):
            return re.findall(r'class="tile" href="/catalog/([^"]+)"', body)

        # Current credits, edition dates, local dates and exact-ID folding
        # determine the same order on the initial page and its fragments.
        ordered = [28, 22, 21, 36, 27, 26, 29]
        assert tiles(music) == [uid(k) for k in ordered], tiles(music)
        for q in ["dr peacock", "dr. peacock", "DR-PEACOCK", "Dr.  Peacock"]:
            assert tiles(page("/catalog?" + urlencode({"q": q}))) == [uid(28)], q
            assert search(q, kind="artist")[0]["musicbrainz"] == uid(28)
            assert api.get("/catalog/suggest?" + urlencode({"q": q}))["results"][0]["href"] == "/catalog/" + uid(28)
        assert tiles(page("/catalog?group=music&q=dr+peacock")) == [uid(28)]
        assert '<span class="total">7</span>' in music
        assert "Latest 2024-01-03" in music and "Latest 2023-08-03" in music
        assert "Latest 2022-05-01" in music and "Latest 2999" not in music
        assert sum((tiles(page(f"/catalog/tiles?group=music&limit=2&offset={i}")) for i in range(0, 7, 2)), []) == tiles(music)
        assert tiles(page("/catalog?group=music&sort=oldest")) == [uid(k) for k in (26, 27, 36, 21, 22, 28, 29)]
        assert tiles(page("/catalog?group=music&sort=title")) == [uid(k) for k in (22, 28, 36, 21, 26, 27, 29)]
        assert not tiles(page("/catalog/tiles?group=music&limit=2&offset=100001"))
        assert api.get("/v1/studios?q=polar")["items"][0]["titles"] == 2
        studio = api.get("/v1/studios/tmdb/company/12?limit=1")
        assert studio["next"] == 1 and studio["items"][0]["id"] == uid(33)
        assert api.get("/v1/genres")["items"] == [dict(name="Drama", titles=2)]
        assert api.get("/v1/genres?group=music")["items"] == [dict(name="Pop", titles=1), dict(name="Rock", titles=2)]
        assert api.get("/v1/genres/titles?genre=drama&group=movies")["items"][0]["id"] == uid(32)
        assert "Drama" in page("/genres") and "North Sea" in page("/genres/drama")
        assert "Rock" in page("/music/genres") and "Northern Rain" in page("/music/genres/rock")
        assert "Polar Pictures" in page("/studios") and "North Sea" in page("/studios/tmdb/company/12")
        page("/")

        # A newly published batch replaces the dating and aliases from the
        # same identities. The enriched tile keeps its Heya title and MBID.
        assert not tiles(page("/catalog?q=staged+alias"))
        manifest["version"] = manifest["checkpoint"]["sequence"] = 4
        manifest["batches"].append(dict(id=uid(4), sequence=4, delta=True, records=2))
        insert("heya_mb_head", [dict(id=1, version=4, manifest=json.dumps(manifest))])
        updated = page("/catalog?group=music")
        assert tiles(updated) == [uid(k) for k in (21, 22, 36, 27, 26, 29, 28)]
        assert "Artist image from Deezer" in card(updated, 21)
        assert "<img" not in card(updated, 28)
        assert search("staged alias")[0]["title"] == "North"
        assert tiles(page("/catalog?q=staged+alias")) == [uid(21)]

        # A substring still finds both namesakes. The better sourced exact
        # match moves ahead of the other as soon as its identity is published.
        assert tiles(page("/catalog?q=wo+ac")) == [uid(26), uid(27)]
        assert tiles(page("/catalog?q=two+acts")) == [uid(26), uid(27)]
        enriched = saved(39, "artist", "Two Acts", "", "Pop", "musicbrainz", uid(27), version=5)
        enriched["providers"] += ["apple", "deezer"]
        body = json.loads(enriched["body"])
        body["artwork"] = [dict(id="saved", source="fanart", category="artistthumb",
                                path="https://assets.fanart.tv/fanart/portrait.jpg")]
        enriched["body"] = json.dumps(body)
        insert("heya_catalog_docs", [enriched])
        insert("heya_visible", [{key: enriched[key] for key in ("token", "entity_id", "language", "version")}])
        assert tiles(page("/catalog?q=Two+Acts")) == [uid(27), uid(26)]
        saved_card = card(page("/catalog?group=music"), 27)
        assert "<img" in saved_card and "Deezer" not in saved_card and "data-cover=" not in saved_card
        assert tiles(page("/catalog/tiles?q=two+acts&limit=1&offset=1")) == [uid(26)]
        assert api.get("/catalog/suggest?q=Two+Acts")["results"][0]["href"] == "/catalog/" + uid(27)
    assert sql("SELECT count(*) FROM projection", "search_test") == "0"
    assert sql("SELECT count(*) FROM river_job", "search_test") == "0"
    coverage_pages(service, sql, insert)
    seeded(base, sql, settings, query)
    print("Search · indexed names, canonical artist IDs, hourly aliases, unified music paging, studios and genres")


if __name__ == "__main__":
    from columnar import clickhouse, postgres
    with postgres() as (base, sql), clickhouse() as (settings, query):
        run(base, sql, settings, query)
