"""Loopback-only checks for optional providers, mappings and catalog privacy."""

import contextlib
import gzip
import json
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from catalog import Api, Service, mbid, postgres, sample

from acceptance import http

SPOT = "0123456789ABCDEFGHIJKL"


@contextlib.contextmanager
def providers():
    calls = Counter()

    class HTTP(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def respond(self, value):
            xml = isinstance(value, bytes)
            body = gzip.compress(value) if xml else json.dumps(value).encode()
            self.send_response(200)
            if xml:
                self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            calls[self.path] += 1
            body = self.rfile.read(int(self.headers["content-length"]))
            if self.path == "/v4/login":
                assert json.loads(body) == {"apikey": "fixture"}
                return self.respond({"data": {"token": "fake-tv-session"}})
            if self.path == "/":
                assert json.loads(body)["variables"]["id"] == 12001
                return self.respond(
                    {
                        "data": {
                            "Media": {
                                "id": 12001,
                                "type": "ANIME",
                                "title": {"english": "Second part", "native": "日本語"},
                            }
                        }
                    }
                )
            assert self.path in ("/v1/oauth2/token", "/api/token")
            assert self.headers["authorization"].startswith("Basic ")
            assert body == b"grant_type=client_credentials"
            token = "fake-spotify-session" if self.path == "/api/token" else "fake-tidal-session"
            self.respond({"access_token": token, "expires_in": 3600})

        def do_GET(self):
            parsed = urlparse(self.path)
            path = parsed.path
            calls[path] += 1
            auth = self.headers.get("authorization")
            if path.startswith("/v4/series/"):
                assert auth == "Bearer fake-tv-session"
                i = int(path.split("/")[3])
                return self.respond({"data": {"id": i, "name": "Show " + str(i)}})
            if path == "/v2/artists/123":
                assert auth == "Bearer fake-tidal-session"
                return self.respond(
                    {
                        "data": {"type": "artists", "id": "123", "attributes": {"name": "Fixture"}},
                        "included": [
                            {"type": "artists", "id": "123", "attributes": {"name": "Self"}},
                            {"type": "artists", "id": "456", "attributes": {"name": "Friend"}},
                            {"type": "artworks", "id": "99", "attributes": {
                                "mediaType": "IMAGE", "files": [
                                    {"href": "https://resources.tidal.com/images/wide.png", "meta": {"width": 1280}},
                                    {"href": "https://resources.tidal.com/images/tiny.png", "meta": {"width": 80}},
                                    {"href": "https://resources.tidal.com/images/card.png", "meta": {"width": 320}},
                                ]
                            }},
                        ],
                    }
                )
            if path == "/v1/artists/" + SPOT:
                assert auth == "Bearer fake-spotify-session"
                return self.respond(
                    {
                        "id": SPOT,
                        "type": "artist",
                        "external_urls": {"spotify": "https://open.spotify.com/artist/" + SPOT},
                    }
                )
            assert auth is None
            if path == "/httpapi":
                assert parse_qs(parsed.query)["aid"] == ["16000"]
                return self.respond(
                    b'<anime id="16000"><type>TV Series</type><titles><title type="main">First part</title></titles><episodes><episode id="99"><epno type="2">S1</epno></episode></episodes></anime>'
                )
            routes = {
                "/3/tv/1200": sample("series-1200.synthetic.json"),
                "/v2/anime/41000": {
                    "id": 41000,
                    "title": "First part",
                    "media_type": "tv",
                    "alternative_titles": {"ja": "テスト"},
                },
                "/api/edge/anime/790": {
                    "data": {
                        "type": "anime",
                        "id": "790",
                        "attributes": {"canonicalTitle": "Second part", "titles": {"en": "Second part"}},
                    }
                },
                "/ws/2/artist/" + mbid(41): {
                    "id": mbid(41),
                    "name": "<script>unsafe</script> & Co",
                    "relations": [
                        {"url": {"resource": u}}
                        for u in [
                            "https://open.spotify.com/artist/" + SPOT,
                            "https://tidal.com/browse/artist/123",
                            "https://www.wikidata.org/wiki/Q567",
                        ]
                    ],
                },
                "/ws/2/artist/" + mbid(42): {
                    "id": mbid(42),
                    "name": "Conflict",
                    "release-groups": [
                        {"id": mbid(101), "title": "Linked album"},
                        {"id": mbid(102), "title": "Unlinked album"},
                    ],
                    "relations": [
                        {"url": {"resource": "https://tidal.com/artist/111"}},
                        {"url": {"resource": "https://tidal.com/artist/222"}},
                    ],
                },
                "/wiki/Special:EntityData/Q567.json": {
                    "entities": {
                        "Q567": {"type": "item", "id": "Q567", "labels": {"da": {"value": "Dansk navn"}}}
                    }
                },
                "/v3.2/music/" + mbid(41): {
                    "mbid_id": mbid(41),
                    "artistthumb": [
                        {"url":"https://assets.fanart.tv/a.jpg","likes":"2"},
                        {"url":"https://assets.fanart.tv/b.jpg","likes":0},
                        {"url":"https://assets.fanart.tv/c.jpg","likes":"-1"},
                        {"url":"https://assets.fanart.tv/fanart/d.jpg","likes":12,"width":"1000","height":"500"},
                        {"url":"https://assets.fanart.tv/fanart/d.jpg","likes":"3"},
                    ],
                    "hdmusiclogo": [{"url": "https://assets.fanart.tv/artist-logo.png"}],
                },
                "/v3.2/music/" + mbid(42): {
                    "mbid_id": mbid(42),
                    "albums": [
                        {"release_group_id": mbid(101), "albumcover": [
                            {"url": "https://assets.fanart.tv/z.jpg", "likes":"17"},
                            {"url": "https://assets.fanart.tv/a.jpg", "likes":"3"},
                        ]},
                        {"release_group_id": mbid(102), "albumcover": [{"url": "https://example.test/foreign.jpg"}]},
                        {"release_group_id": mbid(103), "albumcover": [{"url": "https://assets.fanart.tv/unlisted.jpg"}]},
                    ],
                },
                "/2.0/": {"artist": {"name": "Conflict", "mbid": mbid(41), "stats": {"listeners": "600"}}},
                "/work/detail/123.json": {
                    "status": {"success": "true"},
                    "composer": {"id": "213", "name": "Composer"},
                    "work": {"id": "123", "title": "Symphony", "genre": "Classical"},
                },
            }
            self.respond(routes[path])

    with ThreadingHTTPServer(("127.0.0.1", 0), HTTP) as server:
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", calls
        finally:
            server.shutdown()
            t.join()


def run(api, service, calls, sql):
    def enrich(id, section):
        return api.wait(api.post(f"/v1/catalog/{id}/ensure?section={section}", code=202))["attempts"]

    def read(id):
        return api.get("/v1/catalog/" + id)["record"]

    api.fetch("tv", {"tvdb": "810"})
    api.fetch("tv", {"tvdb": "811"})
    assert calls["/v4/login"] == 1
    artist = api.fetch("artist", {"musicbrainz": mbid(41)})
    assert read(artist)["ids"]["spotify"] == SPOT
    assert enrich(artist, "tidal") == 2 and enrich(artist, "spotify") == 2
    assert read(artist)["counts"]["similar"] == 1
    portrait = next(a for a in read(artist)["artwork"] if a["source"] == "tidal")
    assert portrait["path"].endswith("/wide.png") and portrait["thumbnail"].endswith("/card.png")
    assert calls["/api/token"] == calls["/v1/oauth2/token"] == 1
    assert enrich(artist, "artwork") == enrich(artist, "wikidata") == 1
    assert read(artist)["artwork"][0]["source"] == "fanart"
    thumbs = [a for a in read(artist)["artwork"] if a["category"] == "artistthumb"]
    assert [a.get("likes") for a in thumbs] == [12, 2, 0, None]
    assert (thumbs[0]["width"], thumbs[0]["height"]) == (1000, 500)
    assert thumbs[0]["path"] == "https://assets.fanart.tv/fanart/d.jpg"
    assert "Dansk navn" in read(artist)["aliases"]
    danish = api.get("/v1/catalog/" + artist + "?language=da")
    assert "da-DK" in danish["available_languages"]
    assert danish["record"]["title"] == "Dansk navn"
    assert danish["record"]["evidence"]["title"]["source"] == "wikidata"
    ambiguous = api.fetch("artist", {"musicbrainz": mbid(42)})
    assert "tidal" not in read(ambiguous)["ids"]
    assert enrich(ambiguous, "artwork") == 1
    artist_path = "/v1/catalog/" + ambiguous
    saved = api.get(artist_path)
    assert not saved["record"]["artwork"]
    groups = api.get(artist_path + "/links?relation=release_group")["links"]
    assert len(groups) == 2 and not calls["/ws/2/release-group/" + mbid(103)]
    covers = {g["target"]["value"]: g for g in groups}
    assert covers[mbid(101)]["image"] == "https://assets.fanart.tv/z.jpg"
    assert covers[mbid(101)]["image_likes"] == 17
    assert covers[mbid(101)]["image_source"] == "fanart" and covers[mbid(101)]["source"] == "musicbrainz"
    assert not covers[mbid(102)]["image"]
    conflict = api.wait(api.post(artist_path + "/ensure?section=lastfm", code=202), "failed")
    assert conflict["error_code"] == "identity_conflict"
    assert api.get(artist_path) == saved and calls["/2.0/"] == 1
    api.post(f"/v1/catalog/{ambiguous}/ensure?section=tidal", code=400)
    work = api.fetch("work", {"openopus": "123"})
    assert read(work)["counts"]["artist"] == 1
    anime = api.fetch("anime", {"tmdb": "1200"})
    path = "/v1/catalog/" + anime
    api.post(path + "/ensure?section=anidb:16000", code=400)
    service.cli("catalog", "import", anime, "anime_lists", str(Path(__file__).parent / "fixtures/cours.json"))
    api.post(path + "/ensure?section=anidb:16002", code=400)
    for section in ["anidb:16000", "mal:41000", "anilist:12001", "kitsu:790"]:
        assert enrich(anime, section) == 1
    assert read(anime)["counts"]["franchise"] == 1
    assert read(anime)["counts"]["entry_title"] == 3
    assert read(anime)["title"] == "Example Expedition"
    assert calls["/httpapi"] == 1
    assert "fake-" not in sql("SELECT document FROM source_record UNION ALL SELECT args FROM river_job")
    before = calls.copy()
    with service.run("serve") as local:
        body, headers = http(local + "/catalog?group=music")
        assert b"&lt;script&gt;unsafe&lt;/script&gt;" in body and b"<script>" not in body
        assert headers["Cache-Control"] == "private, no-store"
        profile = http(local + "/catalog/" + artist)[0]
        gallery = http(local + "/catalog/" + artist + "?tab=artwork")[0]
        assert b'href="https://assets.fanart.tv/fanart/d.jpg"' in gallery
        assert b'src="https://assets.fanart.tv/bigpreview/d.jpg"' in gallery
        assert b'src="https://assets.fanart.tv/fanart/d.jpg"' not in gallery
        assert b'href="https://resources.tidal.com/images/wide.png"' in gallery
        assert b'src="https://resources.tidal.com/images/card.png"' in gallery
        assert gallery.index(b">12 likes") < gallery.index(b">2 likes") < gallery.index(b">0 likes")
        assert b"Combined metadata" in profile
        assert b'<h1><img class="title-logo"' in profile and b'artist-logo.png' in profile
        assert b'&lt;script&gt;unsafe&lt;/script&gt; &amp; Co</span></h1>' in profile
        assert b"https://assets.fanart.tv/z.jpg" in http(local + "/catalog/" + ambiguous)[0]
        assert b"Example Expedition" in http(local + "/catalog?q=Expedition")[0]
        assert b'data-stat="movies.cached"' in http(local + "/status")[0]
        http(local + "/v1/catalog/" + artist, 401)
        visitor = {"Host": "heya.media", "X-Forwarded-For": "203.0.113.8"}
        public = http(local + "/catalog/" + artist, headers=visitor)[0]
        assert b"artist-logo.png" in public and b"Combined metadata" not in public
    assert b"Combined metadata" in http(api.base + "/catalog/" + artist)[0]
    assert b"unsafe" not in http(api.base + "/")[0]
    assert calls == before
    print(
        "Optional providers · charged auth and reuse, mapped anime, music identities, safe local browsing and no secrets in jobs"
    )


if __name__ == "__main__":
    with postgres() as (base, execute), providers() as (origin, calls):
        execute("CREATE DATABASE metadata")
        service = Service(
            "heya-metadata",
            base + "/metadata",
            HEYA_METADATA_ENABLED="fixture_login",
            HEYA_METADATA_FIXTURE_ORIGIN=origin,
        )
        service.cli("migrate")
        token = service.cli("client", "add", "test").strip()
        with service.run("serve") as url, service.run("worker"):
            run(Api(url, token), service, calls, lambda query: execute(query, "metadata"))
