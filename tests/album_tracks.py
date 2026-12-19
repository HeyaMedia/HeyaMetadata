"""One album page across published stores and a late MusicBrainz release."""

from html import unescape
import re
from concurrent.futures import ThreadPoolExecutor
from catalog import Api, Service, Stub, mbid, postgres
from acceptance import http, eventually


def scenario(api, stub, cli, sql):
    date = "2024-07-10"
    album = {"id": mbid(2), "title": "Sky", "first-release-date": date, "primary-type": "Album"}
    artist = {"id": mbid(1), "name": "Singer"}
    credit = [{"artist": artist, "name": "Singer"}]
    stub.routes["/ws/2/artist/" + mbid(1)] = {
        **artist,
        "release-groups": [album],
        "relations": [{"url": {"resource": u}} for u in [
            "https://music.apple.com/artist/51", "https://www.deezer.com/artist/61",
        ]],
    }
    edition = {"id": mbid(3), "title": "空", "date": date, "artist-credit": credit}
    stub.routes["/ws/2/release-group/" + mbid(2)] = {
        **album, "releases": [edition], "artist-credit": credit,
        "aliases": [{"name": "空", "locale": "ja", "primary": True}],
    }
    songs = ["Snow", "Rain", "Clouds"]
    stub.routes["/lookup"] = {"results": [
        {"collectionName": "Sky", "wrapperType": "collection", "collectionId": 52, "artistName": "Singer",
         "artistId": 51, "releaseDate": date},
        *[{"wrapperType": "track", "kind": "song", "collectionId": 52, "trackId": n + 100,
           "trackName": name, "trackNumber": n, "trackTimeMillis": n * 10000 + 180100, "artistName": "Singer"}
          for n, name in enumerate(songs, 1)],
    ]}
    stub.routes["/album/62"] = {
        "id": 62, "title": "Sky", "release_date": date, "artist": {"id": 61, "name": "Singer"},
        "tracks": {"data": [
            {"id": n + 200, "title": name, "duration": n * 10 + 180, "isrc": f"JPAAA240000{n}"}
            for n, name in enumerate(songs, 1)
        ]},
    }
    endpoint = "/ws/2/release/" + mbid(3)
    stub.routes[endpoint] = {
        **edition, "release-group": album,
        "relations": [{"url": {"resource": "https://www.deezer.com/album/62"}}],
        "media": [{"position": 1, "track-count": 3, "tracks": [
            {"id": mbid(n + 40), "title": name, "position": n, "length": n * 10000 + 180110,
             "recording": {"title": name, "id": mbid(n + 10), "isrcs": [f"JPAAA240000{n}"]}}
            for n, name in enumerate(["雪", "雨", "雲"], 1)
        ]}],
    }

    singer = api.fetch("artist", {"musicbrainz": mbid(1)})
    group = api.fetch("release_group", {"musicbrainz": mbid(2)})
    release = api.get(f"/v1/catalog/{group}/links?relation=release")["links"][0]["entity_id"]
    apple = api.fetch("release", {"apple": "52"})
    deezer = api.fetch("release", {"deezer": "62"})
    assert len({group, release, apple, deezer}) == 4

    def page(uid, lang="en-US"):
        return http(f"{api.base}/catalog/{uid}?from={singer}&language={lang}")[0].decode()

    before = page(group)
    assert before.count('class="track-no"') == 3 and 'class="versions"' not in before
    assert before.count('data-title-source="deezer"') == 3
    assert stub.calls[endpoint] == 0
    lookup = f"/catalog/{group}/lookup/{release}"
    assert lookup in before
    headers = {"Origin": api.base, "X-Heya-Local": "lookup"}
    assert api.send(lookup, {}, headers=headers)[0] == "pending"
    eventually(lambda: api.get(lookup) == "ready")
    assert stub.calls[endpoint] == 1
    entry = api.get("/v1/catalog/" + release)
    assert entry["record"]["ids"] == {"musicbrainz": mbid(3)}
    assert api.get("/v1/catalog/" + deezer)["record"]["ids"] == {"deezer": "62"}
    assert api.get("/v1/catalog/" + release + "/links?relation=url")["links"][0]["title"].endswith("/62")
    cli("catalog", "rebuild", release)
    assert api.get("/v1/catalog/" + release) == entry
    assert api.post("/v1/discoveries", {"kind": "release", "ids": {"musicbrainz": mbid(3), "deezer": "62"}})["state"] == "needs_selection"
    state = "SELECT head,(SELECT count(*) FROM river_job) FROM stream"
    saved, calls = sql(state), stub.calls.copy()
    for uid in (group, apple, deezer, release):
        html = page(uid)
        assert lookup not in html and 'class="versions"' not in html
        assert '<b dir="auto">雪</b>' in html and '<small dir="auto">Snow</small>' in html
        assert '<option value="musicbrainz" selected>MusicBrainz</option>' in html
        assert 'id="track-source"' in html and '<details class="tracklist"' not in html
        rows = re.findall(r'<li data-title-source="musicbrainz"><a class="song".*?</li>', html)
        assert len(rows) == 3, uid
        for row in rows:
            assert re.findall('data-provider="([^"]+)"', row) == ["musicbrainz", "deezer", "apple"]
            assert row.count('data-preview=') == 1
            assert row.count('data-youtube=') == 1
            href = re.search(r'<a class="song" href="([^"]+)"', row)[1]
            assert f'data-href="{href}"' in row and f'data-artist-href="/catalog/{singer}"' in row
            assert row.count('target="_blank" rel="noopener noreferrer"') == 3
            for url in ["https://musicbrainz.org/recording/", "https://music.apple.com/song/", "https://www.deezer.com/track/"]:
                assert f'href="{url}' in row
            assert b"Load details" in http(api.base + href)[0]
    assert '<b dir="auto">雪</b>' in page(group, "ja-JP")
    for source in ("deezer", "apple"):
        changed = page(group, "ja-JP&track_source=" + source)
        assert '<b dir="auto">Snow</b>' in changed
        assert f'<option value="{source}" selected>' in changed
        assert f'&amp;track_source={source}#details' in changed
        assert f'name="track_source" value="{source}"' in changed
        assert 'name="lang" value="ja"' in changed
        assert changed.count(f'data-title-source="{source}"') == 3
    assert sql(state) == saved and stub.calls == calls
    audio(api, stub, sql, page(group), apple, deezer)
    youtube(api, stub, sql, page(group), group, singer, apple)


def youtube(api, stub, sql, html, group, artist, other):
    head = sql("SELECT head FROM stream")
    paths = re.findall(r'data-youtube="([^"]+)"', html)
    queue_auth = {"Origin": api.base, "X-Heya-Local": "queue"}
    auth = {**queue_auth, "X-Heya-Local": "youtube"}
    first, second, third = paths
    before = stub.calls.copy()
    for uid in (group, artist):
        playlist = f"/catalog/{uid}/queue"
        api.send(playlist, {}, 403, auth)
        tracks = api.send(playlist, {}, headers=queue_auth)[0]["tracks"]
        assert [t["youtube"] for t in tracks] == paths, tracks
        assert all(t["preview"] and t["artist"]=="Singer" for t in tracks)
        assert all(t["artist_href"] == f"/catalog/{artist}" for t in tracks)
        assert [t["href"] for t in tracks] == re.findall('data-href="([^"]+)"', html)
        selected = api.send(playlist + "?track_source=deezer", {}, headers=queue_auth)[0]["tracks"]
        assert selected[0]["title"] == "Snow" and selected[0]["youtube"] == first
        assert selected[0]["href"] != tracks[0]["href"] and selected[0]["artist_href"] == tracks[0]["artist_href"]
    api.send(first, {}, 403)
    api.send(first, {}, 403, {**auth, "Origin": "https://other.example"})
    api.send(f"/catalog/{other}/youtube/" + first.rsplit("/", 1)[1], {}, 404, auth)
    assert api.get(first)["state"] == "missing" and stub.calls == before
    search, details = "/youtube/v3/search", "/youtube/v3/videos"
    ids = ["wrong000001", "cover000001", "match000001", "bad/id"]

    def candidates(params):
        assert params["type"] == ["video"] and params["videoEmbeddable"] == ["true"]
        assert params["videoSyndicated"] == ["true"] and "key" not in params
        assert "Singer" in params["q"][0]
        return {"items": [{"id": {"videoId": v}} for v in ids]}

    def video(v, name, duration):
        return {"id": v, "snippet": {"title": name, "channelId": "c", "channelTitle": "Singer"},
                "status": {"privacyStatus": "public", "embeddable": True},
                "contentDetails": {"duration": duration}}

    def check(params):
        assert params["id"] == [",".join(ids[:3])]
        return {"items": [video(ids[0], "雪", "PT10M"), video(ids[1], "雪 (cover)", "PT3M10S"),
                          video(ids[2], "雪", "PT3M10S"), video("extra000001", "雪", "PT3M10S")]}

    stub.routes.update({search: candidates, details: check})
    sql("UPDATE provider_budget SET allowance=1 WHERE provider='youtube'")

    def play(url):
        return api.send(url, {}, headers=auth)[0]

    with ThreadPoolExecutor(max_workers=6) as clients:
        assert all(r["state"] in ("pending", "ready") for r in clients.map(play, [first] * 6))
    eventually(lambda: api.get(first)["state"] == "ready")
    assert play(first) == {"state":"ready", "video":ids[2], "channel":"Singer", "title":"雪"}
    artist_page = http(api.base + "/catalog/" + artist)[0].decode()
    assert 'data-video-id="match000001"' in artist_page
    assert 'data-video-title="雪"' in artist_page and 'data-video-id="cover000001"' not in artist_page
    assert play(second)["state"] == "paused"
    assert sql("SELECT used FROM provider_usage WHERE provider='youtube'") == "1"
    assert stub.calls[search] == stub.calls[details] == 1
    sql("UPDATE provider_budget SET allowance=3 WHERE provider='youtube'")
    stub.routes[search] = {"items":[]}
    assert play(second)["state"] == "pending"
    eventually(lambda: api.get(second)["state"] == "missing")
    assert play(second)["state"] == "missing" and stub.calls[search] == 2
    stub.routes[search] = (403, {"error":{"errors":[{"reason":"quotaExceeded"}]}})
    assert play(third)["state"] == "pending"
    eventually(lambda: api.get(third)["state"] == "paused")
    assert play(first)["state"] == "ready" and stub.calls[search] == 3
    assert sql("SELECT head FROM stream") == head
    song_page(api, stub, first, artist, other, sql)
    print("Video · artist and album queues, candidate validation, one search charge, misses and quota pause")


def song_page(api, stub, lookup, artist, apple_album, sql):
    # The MusicBrainz recording is still a reference when Apple details arrive.
    # Opening the shared UUID should find its album and sibling without a search.
    track = lookup.rsplit("/", 1)[1]
    stub.routes["/lookup"] = {"results": [{
        "wrapperType": "track", "kind": "song", "collectionId": 52, "collectionName": "Sky",
        "artistId": 51, "artistName": "Singer", "trackId": 101, "trackName": "Snow",
        "trackTimeMillis": 190100, "primaryGenreName": "Sibling genre",
    }]}
    sibling = api.fetch("recording", {"apple": "101"})
    assert sibling != track
    stub.routes["/ws/2/recording/" + mbid(11)] = {
        "id": mbid(11), "title": "雪", "length": 190110, "isrcs": ["JPAAA2400001"],
        "relations": [{"url": {"resource": "https://music.apple.com/jp/song/999"}}],
    }

    def check():
        before = stub.calls.copy()
        jobs = sql("SELECT count(*) FROM river_job")
        for uid in (track, sibling):
            page = http(api.base + "/catalog/" + uid)[0].decode()
            assert 'data-youtube="' + lookup + '"' in page
            assert 'data-artist-href="/catalog/' + artist + '"' in page
            assert 'data-href="/catalog/' + uid + '?from=' in page
            assert 'youtube.com/watch?v=match000001' in page
            # The head's structured data lists every exact ID, so the hero starts at the body.
            hero, details = page.split("<body>", 1)[1].split("</article>", 1)
            recording = "musicbrainz.org/recording/" + mbid(11)
            assert "music.apple.com/song/101" in hero and recording not in hero
            assert recording in details and "Listen on" in hero
            album = apple_album if uid == sibling else lookup.split("/")[2]
            assert f'href="/catalog/{album}"' in page
            assert 'music.apple.com/jp/song/999' not in hero
            assert 'Sibling genre' in page
        assert before == stub.calls and sql("SELECT count(*) FROM river_job") == jobs

    check()
    assert api.fetch("recording", {"musicbrainz": mbid(11)}) == track
    check()


def audio(api, stub, sql, html, apple, deezer):
    paths = re.findall(r'data-preview="([^"]+)"', html)
    assert len(paths) == 3 and all(p.startswith(f"/catalog/{deezer}/preview/") for p in paths)
    auth = {"Origin": api.base, "X-Heya-Local": "preview"}
    first, blocked, absent = paths
    head = sql("SELECT head FROM stream")
    endpoint = "/album/62"
    previous = stub.calls[endpoint]
    rows = stub.routes[endpoint]["tracks"]["data"]
    signed = "https://cdnt-preview.dzcdn.net/api/1/audio.mp3?hdnea=synthetic-ticket"
    rows[0]["preview"] = signed
    rows[1]["preview"] = "https://cdnt-preview.dzcdn.net.other.example/api/1/audio.mp3"
    rows[2].update(readable=False, preview=signed)
    assert api.get(first)["state"] == "missing"
    api.send(first, {}, 403)
    api.send(first, {}, 403, {**auth, "Origin": "https://other.example"})
    api.send(first, {}, 403, {**auth, "X-Heya-Local": "lookup"})
    api.send(first.replace(deezer, apple), {}, 404, auth)
    assert stub.calls[endpoint] == previous

    def click(path):
        body, headers = api.send(path, {}, headers=auth)
        assert "no-store" in headers["Cache-Control"]
        return body

    with ThreadPoolExecutor(max_workers=8) as clients:
        assert all(r["state"] in ("pending", "ready") for r in clients.map(click, [first] * 8))
    eventually(lambda: api.get(first)["state"] == "ready")
    assert click(first) == {"state": "ready", "url": signed}
    assert click(blocked) == click(absent) == {"state": "missing"}
    assert stub.calls[endpoint] == previous + 1
    assert sql("SELECT count(*) FROM deezer_preview") == "1"
    assert sql("SELECT count(*) FROM source_record WHERE document::text LIKE '%synthetic-ticket%'") == "0"
    assert sql("SELECT count(*) FROM river_job WHERE args::text LIKE '%synthetic-ticket%'") == "0"
    assert "synthetic-ticket" not in str(api.get("/v1/catalog/" + deezer))
    assert "synthetic-ticket" not in str(api.get("/stats/activity"))

    # Expired URLs never play and an explicit click starts one new generation.
    sql("UPDATE source_record SET fresh_until=now() WHERE kind='album_preview'")
    assert api.get(first) == {"state": "missing"}
    rows[0]["preview"] = signed + "-new"
    assert click(first)["state"] == "pending"
    eventually(lambda: api.get(first).get("url") == signed + "-new")
    assert stub.calls[endpoint] == previous + 2
    assert sql("SELECT head FROM stream") == head
    sql("UPDATE source_record SET fresh_until=now() WHERE kind='album_preview'")
    stub.routes[endpoint] = {"id": 666, "tracks": {"data": rows}}
    assert click(first)["state"] == "pending"
    eventually(lambda: api.get(first)["state"] == "failed")
    assert click(first) == {"state": "failed"}
    assert stub.calls[endpoint] == previous + 3
    assert sql("SELECT head FROM stream") == head
    print("Audio · verified album membership, single flight, URL expiry, missing previews and mismatched ID")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        token = service.cli("client", "add", "albums").strip()
        with service.run("serve") as host, service.run("worker"):
            scenario(Api(host, token), stub, service.cli, lambda s: execute(s, "metadata"))
        before = stub.calls.copy()
        with service.run("serve") as host:
            # A visitor behind the proxy sees the same pages and playback as the
            # operator, but never edition review or the evidence tabs.
            visitor = {"Host": "heya.media", "X-Forwarded-For": "203.0.113.9",
                       "User-Agent": "Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Version/17.0 Safari/605.1.15"}
            assert b"Browse the catalogue" in http(host + "/", headers=visitor)[0]
            http(host + "/v1/search?q=singer", 401, headers=visitor)
            played = 0
            for identifier in (1, 2):
                uid = execute(f"SELECT entity_id FROM claim WHERE scheme='musicbrainz' AND value='{mbid(identifier)}'", "metadata")
                path = f"{host}/catalog/{uid}"
                page, headers = http(path, headers=visitor)
                if identifier == 1:
                    assert b"data-enrich=" in page and "X-Robots-Tag" not in headers
                    hero = page.split(b'<article class="feature artist">', 1)[1].split(b"</article>", 1)[0]
                    assert hero.index(b"<h1") < hero.index(b'<div class="info">')
                assert headers["Cache-Control"].startswith("public"), headers["Cache-Control"]
                for marker in (b"data-review=", b"tab=json", b"tab=sources"):
                    assert marker not in page, marker
                http(path + "?tab=json", 400, headers=visitor)
                # Spoofing loopback through the proxy never makes a visitor the operator.
                spoofed = {**visitor, "Host": host.split("//")[1], "Origin": host, "X-Heya-Local": "review"}
                http(f"{path}/grouping", 403, method="POST", headers=spoofed)
                queue = re.search(rb'data-queue="([^"]+)"', page)
                if not queue:
                    continue
                played += 1
                url = host + unescape(queue.group(1).decode())
                ask = {**visitor, "Origin": "https://heya.media", "X-Heya-Local": "queue"}
                http(url, method="POST", headers=ask)
                # Another site's page and crawlers start nothing.
                http(url, 403, method="POST", headers={**ask, "Origin": "https://elsewhere.example"})
                http(url, 403, method="POST", headers={**ask, "User-Agent": "Googlebot/2.1"})
            assert played
        assert stub.calls == before
    print("Catalogue · one mode: visitors play, only the operator reviews editions")
    print("Album · late MusicBrainz publication, protected store IDs, unified tracks and source links")
