"""Public catalogue reads against the synthetic MusicBrainz snapshot."""
import html
import json
import re
from urllib import error, request

from musicbrainz import uid


def check(url):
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
    artist = root + "/artist/" + uid(1000)
    unlinked = root + "/artist/" + uid(1001)
    group = root + "/release-group/" + uid(2115)
    release = root + "/release/" + uid(3102)
    recording = root + "/recording/" + uid(4001)
    nested = recording + "?release=" + uid(3102)

    artists = page(root)
    assert artist in artists and unlinked in artists and "Archive &lt;Trio&gt;" in artists
    assert unlinked in page(root + "?q=Orkestret")
    assert artist in page(root + "?q=Pen+%26+Ink")
    assert artist in page(root + "?q=" + uid(1000))
    assert "Updated" not in artists and "Second" not in artists
    assert "&lt;script&gt;" in page(root + "?q=%3Cscript%3E")
    profile = page(unlinked)
    assert artist in profile and "Orkestret" in profile and "Danish group" in profile
    assert "javascript:" not in profile and "data-lookup" not in profile

    # Cursor pages in both directions. Searches use a separate offset.
    groups = page(root + "?kind=release-group")
    more = follow(groups, "next")
    assert groups == follow(more, "prev")
    assert set(re.findall(r'href="(/music/brainz/release-group/[^"]+)"', groups)).isdisjoint(
        re.findall(r'href="(/music/brainz/release-group/[^"]+)"', more))
    albums = page(root + "?kind=release-group&q=Album")
    assert "<small>116</small>" in albums
    assert "Album" in follow(albums, "next")

    overview = page(artist)
    assert group in overview and "Release groups <small>116</small>" in overview
    assert "Album 115" not in follow(overview, "next")
    assert "Album 0" in page(artist + "?offset=96")
    editions = page(group)
    assert artist in editions and release in editions and "Releases <small>103</small>" in editions
    assert "Edition 0" in page(group + "?offset=96")
    tracks = page(release)
    assert group in tracks and nested in tracks and "First &lt;track&gt;" in tracks and "3:05" in tracks
    song = page(nested)
    assert "Studio &amp; Live" in song and "First work" in song and "DKXXX0400001" in song
    assert artist in song and release in song
    page(recording, 404)  # No standalone recording file in this fixture.
    page(recording + "?release=" + uid(3101), 404)
    page(root + "/recording/" + uid(4000) + "?release=" + uid(3102), 404)
    page(root + "/artist/" + uid(2), 404)
    page(root + "/unknown/" + uid(1), 404)
    page(root + "?kind=unknown", 400)
    page(artist + "?offset=-1", 400)

    # Published Heya results come first. A matching name is insufficient to
    # deduplicate a result. Only the exact external identity can hide a hit.
    music = page("/catalog?group=music")
    assert unlinked in music and artist not in music
    assert unlinked in page("/catalog?q=Orkestret")
    assert unlinked not in page("/catalog?group=movies&q=Orkestret")
    assert "No records found" not in page("/catalog?group=music&q=Orkestret")
    search = page("/catalog?q=Prolific")
    saved = re.search(r'class="tile" href="(/catalog/[0-9a-f-]+)"', search)
    assert saved and artist not in search and search.index(saved[1]) < search.index(unlinked)
    assert artist in page(saved[1])
    graph = saved[1] + "/graph"
    assert graph in page("/music/connections")
    with request.urlopen(url + graph + ".json", timeout=12) as result:
        body = json.load(result)
    assert body["center"]["title"] == "Prolific"
    assert any(node["title"] == "Latest" and node["class"] == "membership" for node in body["nodes"])
    print("MusicBrainz UI · aliases, catalogue, cursors, discographies, tracks and embedded recordings")
