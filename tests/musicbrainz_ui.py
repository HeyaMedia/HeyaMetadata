"""One artist identity for public pages, the API and local provider jobs."""
import html
import json
import re
from concurrent.futures import ThreadPoolExecutor
from urllib import error, request

from musicbrainz import uid
from catalog import Api, eventually
from acceptance import http
from previews import PNG


def check(url, service, token, stub, sql):
    api = Api(url, token)
    def page(path, code=200):
        try:
            response = request.urlopen(url + path, timeout=12)
        except error.HTTPError as exc:
            response = exc
        with response:
            assert response.status == code, (path, response.status)
            if code != 200:
                return
            assert "no-store" in response.headers["Cache-Control"]
            assert "default-src 'none'" in response.headers["Content-Security-Policy"]
            assert response.headers.get_content_type() == "text/html"
            content = response.read().decode().split('<main class="wrap" id="content">')[1].split("</main>")[0]
            assert "private fixture data" not in content and "<Trio>" not in content
            return content

    def follow(body, rel):
        match = re.search(fr'<a rel="{rel}" href="([^"]+)">', body)
        assert match, body[:300]
        return page(html.unescape(match[1]))

    root = "/music/brainz"
    artist = "/catalog/" + uid(1000)
    unlinked = "/catalog/" + uid(1001)
    group = "/catalog/" + uid(2115)
    release = "/catalog/" + uid(3102)
    recording = "/catalog/" + uid(4001)
    nested = recording + "?release=" + uid(3102)

    artists = page(root)
    assert artist in artists and unlinked in artists and "Archive &lt;Trio&gt;" in artists
    assert unlinked in page(root + "?q=Orkestret")
    assert artist in page(root + "?q=Pen+%26+Ink")
    assert artist in page(root + "?q=" + uid(1000))
    assert "Updated" not in artists and "Second" not in artists
    assert "&lt;script&gt;" in page(root + "?q=%3Cscript%3E")
    music = page("/catalog?group=music")
    assert unlinked in music and artist in music and "mb-results" not in music
    assert unlinked in page("/catalog?q=Orkestret")
    assert unlinked not in page("/catalog?group=movies&q=Orkestret")
    assert "No records found" not in page("/catalog?group=music&q=Orkestret")
    search = page("/catalog?q=Prolific")
    assert search.count('class="tile" href="' + artist + '"') == 1 and unlinked in search
    assert sql("SELECT count(*) FROM lookup_extra") == "0"
    assert sql("SELECT count(*) FROM claim WHERE value='" + uid(1001) + "'") == "0"
    crawler = request.Request(url + unlinked, headers={"Host": "heya.media",
        "X-Forwarded-For": "203.0.113.8", "User-Agent": "Googlebot/2.1"})
    with request.urlopen(crawler) as response:
        assert b"Orkestret" in response.read()
    assert sql("SELECT count(*) FROM lookup_extra") == "0"
    assert sql("SELECT count(*) FROM claim WHERE value='" + uid(1001) + "'") == "0"
    with request.urlopen(url + root + "/artist/" + uid(1001) + "?language=en-US") as redirect:
        assert redirect.url == url + unlinked
    profile = page(unlinked)
    assert artist in profile and "Orkestret" in profile and "Danish group" in profile
    assert "Genius" in profile and "Deezer" in profile and "Qobuz" in profile
    assert "javascript:" not in profile and "data-lookup" not in profile
    assert "Artist relationships" in profile and "member of band" in profile
    # The mirror is immediately usable before a worker has started.
    pending = int(sql("SELECT count(*) FROM lookup_extra"))
    assert pending > 0
    item = api.get("/v1" + unlinked)
    assert item["record"]["ids"]["deezer"] == "12345"
    saved = "/catalog/" + item["record"]["id"]
    assert api.get("/v1" + saved) == item
    assert api.get("/v1" + unlinked + "/sources")["result"] == item
    assert api.get("/v1" + unlinked + "/links?relation=artist")["links"][0]["role"] == "member of band"
    assert api.get("/v1" + unlinked + "/discography")["artist_id"] == item["record"]["id"]
    assert json.loads(service.cli("catalog", "get", uid(1001))) == item
    progress = api.get(saved + "/enrichment")
    assert progress["pending"]
    states = {p["name"]: p["state"] for p in progress["providers"]}
    assert states["MusicBrainz"] == "ready" and states["Deezer"] == "waiting", states
    assert sum(p["name"] == "Deezer" for p in progress["providers"]) == 1
    visitor = {"Host":"heya.media", "X-Forwarded-For":"203.0.113.8", "User-Agent":"Mozilla/5.0"}
    assert "no-store" in http(url + unlinked, headers=visitor)[1]["Cache-Control"]
    with request.urlopen(url + saved + "?language=da") as redirect:
        assert redirect.url == url + unlinked + "?lang=da"
    assert int(sql("SELECT count(*) FROM lookup_extra")) == pending
    assert not stub.calls

    # Cursor pages in both directions. Searches use a separate offset.
    groups = page(root + "?kind=release-group")
    more = follow(groups, "next")
    assert groups == follow(more, "prev")
    assert set(re.findall(r'href="(/catalog/[0-9a-f-]{36})"', groups)).isdisjoint(
        re.findall(r'href="(/catalog/[0-9a-f-]{36})"', more))
    albums = page(root + "?kind=release-group&q=Album")
    assert "<small>116</small>" in albums
    assert "Album" in follow(albums, "next")

    overview = page(artist)
    assert "Album 0" in overview and "Album 115" in overview and "Filter discography" in overview
    assert "Album 0" in page(artist + "?offset=96")
    assert group in overview and "/music/brainz/release-group/" not in overview
    with request.urlopen(url + root + "/release-group/" + uid(2115)) as legacy:
        assert legacy.url == url + group
    editions = page(group)
    assert artist in editions and "Load tracks" in editions and 'class="feature"' in editions
    assert "mb-header" not in editions and "/music/brainz/release/" not in editions
    assert api.get("/v1" + group)["record"]["ids"]["musicbrainz"] == uid(2115)
    with request.urlopen(url + "/sitemaps/music.xml") as sitemap:
        urls = sitemap.read().decode()
        assert group in urls and unlinked in urls and saved not in urls
    endpoint = re.search(r'data-lookup="([^"]+)"', editions)[1]
    assert api.get(endpoint) == "unknown"
    # The source can be ready just before its edition is in ClickHouse.
    # Simulate that interval, then publish the edition through the reader.
    sql(f"""INSERT INTO source_record(provider,kind,external,language,generation,
                 requested_by,state,deadline,document,revision,entity_id,fresh_until)
            VALUES('musicbrainz','release','{uid(3102)}','und',gen_random_uuid(),
                 gen_random_uuid(),'ready',now()+interval '10 minutes','{{}}',1,
                 '{endpoint.split('/')[-1]}',now()+interval '1 hour')""")
    assert api.get(endpoint) == "pending"
    sql(f"DELETE FROM source_record WHERE external='{uid(3102)}' AND kind='release'")
    tracks = page(release)
    assert api.get(endpoint) == "ready" and "First &lt;track&gt;" in page(group)
    assert group in tracks and "First &lt;track&gt;" in tracks and "3:05" in tracks
    song = page(nested)
    assert "Studio &amp; Live" in song and "First work" in song and "DKXXX0400001" in song
    assert artist in song and release in song
    # The song page can also use its saved release credit before a standalone
    # recording snapshot exists. An explicit release must still match.
    assert "First &lt;track&gt;" in page(recording)
    page(recording + "?release=" + uid(3101), 404)
    page(root + "/recording/" + uid(4000) + "?release=" + uid(3102), 404)
    page(root + "/artist/" + uid(2), 404)
    page(root + "/unknown/" + uid(1), 404)
    page(root + "?kind=unknown", 400)
    page(artist + "?offset=-1", 400)

    graph = artist + "/graph"
    assert graph in page("/music/connections")
    with request.urlopen(url + graph + ".json", timeout=12) as result:
        body = json.load(result)
    assert body["center"]["title"] == "Prolific"
    assert any(node["title"] == "Latest" and node["class"] == "membership" for node in body["nodes"])
    # A direct API read also publishes a previously unvisited artist.
    before = int(sql("SELECT count(*) FROM lookup_extra"))
    intent = api.post("/v1/lookups", {"key":uid(76), "evidence":{"kind":"artist","ids":{"musicbrainz":uid(1)}}}, 202)
    with ThreadPoolExecutor(max_workers=4) as readers:
        replies = list(readers.map(lambda _: api.get("/v1/catalog/" + uid(1)), range(4)))
    assert all(item == replies[0] for item in replies)
    latest = replies[0]["record"]
    assert latest["title"] == "Latest"
    complete = api.get("/v1/lookups/" + intent["request_id"])
    assert complete["state"] == "ready" and complete["entity_id"] == latest["id"]
    assert sql("SELECT count(*) FROM source_record WHERE external='" + uid(1) + "' AND provider='musicbrainz'") == "1"
    assert int(sql("SELECT count(*) FROM lookup_extra")) > before
    stub.routes["/artist/12345"] = dict(id=12345, name="Archive <Trio>", nb_fan=981,
                                      picture_xl="https://cdn-images.dzcdn.net/images/artist/abcd/1000x1000.jpg")
    stub.routes["/preview"] = PNG
    with service.run("worker"):
        eventually(lambda: int(sql("SELECT count(*) FROM lookup_extra")) == 0)
    assert stub.calls["/artist/12345"] == 1 and not any(k.startswith("/ws/2/") for k in stub.calls)
    after = api.get("/v1" + unlinked)
    assert after["revision"] > item["revision"] and after["record"]["metrics"]["deezer.fans"] == 981
    assert after["record"]["id"] == item["record"]["id"]
    progress = api.get(saved + "/enrichment")
    assert not progress["pending"] and progress["revision"] == after["revision"]
    assert http(url + unlinked, headers=visitor)[1]["Cache-Control"].startswith("public")
    # A committed revision waiting for ClickHouse is not cacheable yet.
    sql(f"INSERT INTO catalog_delivery(entity_id,language,token) VALUES ('{item['record']['id']}','und','{uid(7300)}')")
    assert api.get(saved + "/enrichment")["pending"]
    sql(f"DELETE FROM catalog_delivery WHERE token='{uid(7300)}'")
    profile = page(unlinked)
    preview = re.search(r'src="(/images/v1/[a-f0-9]{64}\.webp)"', profile)[1]
    assert sql("SELECT count(*) FROM lookup_extra") == "0"
    for _ in range(3):
        assert http(url + preview)[0][:4] == b"RIFF"
    assert sql("SELECT count(*) FROM lookup_extra") == "0" and stub.calls["/preview"] == 1
    assert page("/catalog?group=music").count('class="tile" href="' + unlinked + '"') == 1
    various = "/catalog/89ad4ac3-39f7-470e-963a-56509c546377"
    first = page(various)
    assert "Compilations <small>25</small>" in first and "Sampler 24" in first
    assert "Sampler 0<" not in first
    second = page(various + "?offset=24")
    assert "Sampler 0<" in second and "Sampler 24" not in second
    assert sql("SELECT count(*) FROM lookup_extra") == "0"
    assert sql("SELECT count(*) FROM claim WHERE value='" + uid(5024) + "'") == "0"
    print("MusicBrainz UI · aliases, catalogue, cursors, discographies, tracks and embedded recordings")
