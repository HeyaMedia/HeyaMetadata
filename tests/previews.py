"""Local-only fixture for image caching and public activity redaction."""
import base64
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re
import tempfile
import time

from catalog import Api, Service, Stub, postgres
from acceptance import http

PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")


def run(base, origin, folder, stub):
    service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin,
                      HEYA_METADATA_IMAGE_CACHE_DIR=folder)
    service.cli("migrate")
    token = service.cli("client", "add", "cache-test").strip()

    def preview(_):
        time.sleep(0.15)
        return 200, PNG

    stub.routes["/preview"] = preview
    stub.routes["/3/movie/77"] = dict(id=77, title="Private film", poster_path="/poster.jpg",
                                      backdrop_path="/background.jpg")
    with service.run("serve") as host:
        api = Api(host, token)
        with service.run("worker"):
            entity = api.fetch("movie", {"tmdb": "77"})
        data, headers = http(host + "/stats/activity")
        assert "no-store" in headers["Cache-Control"]
        feed = json.loads(data)
        assert feed["throughput"] == dict(completed_5m=1, completed_1h=1, failed_5m=0), feed
        assert feed["jobs"][0]["entity_id"] == entity and feed["jobs"][0]["title"] == "Private film"
        assert b"Private film" not in http(host + "/stats/activity", headers={"Host": "invalid.example"})[0]
        record = api.get("/v1/catalog/" + entity)["record"]
        assert {a["path"] for a in record["artwork"]} == {"/poster.jpg", "/background.jpg"}
        page = http(host + "/catalog/" + entity + "?tab=artwork")[0].decode()
        assert 'href="https://image.tmdb.org/t/p/original/poster.jpg"' in page
        assert 'src="https://image.tmdb.org/' not in page
        urls = list(dict.fromkeys(re.findall(r'src="(/images/v1/[a-f0-9]{64}\.webp)"', page)))
        assert len(urls) >= 2
        url = urls[0]
        http(host + "/images/v1/" + "f" * 64 + ".webp", 404)
        assert stub.calls["/preview"] == 0
        with ThreadPoolExecutor(max_workers=8) as clients:
            responses = list(clients.map(lambda _: http(host + url), range(8)))
        assert stub.calls["/preview"] == 1
        assert sum(headers["X-Heya-Image-Cache"] == "miss" for _, headers in responses) == 1
        first, headers = responses[0]
        assert first[:4] == b"RIFF" and first[8:12] == b"WEBP"
        assert headers["Content-Type"] == "image/webp" and "immutable" in headers["Cache-Control"]
        assert http(host + url, 304, headers={"If-None-Match": "W/" + headers["ETag"]})[0] == b""
        assert len(list(Path(folder).rglob("*.webp"))) == 1
        stub.routes["/preview"] = 200, b"broken"
        for _ in range(2):
            http(host + urls[1], 404)
        assert stub.calls["/preview"] == 2
        usage = json.loads(http(host + "/stats")[0])["image_cache"]
        assert usage == {"files":1,"bytes":len(first),"limit_bytes":5_000_000_000,
                         "hits":8,"misses":2,"failures":1}, usage
    with service.run("serve") as host:
        assert http(host + url)[0] == first
        usage = json.loads(http(host + "/stats")[0])["image_cache"]
        assert usage["files"] == usage["hits"] == 1 and usage["misses"] == 0
        assert stub.calls["/preview"] == 2
    with service.run("serve") as public:
        visitor = {"Host": "heya.media", "X-Forwarded-For": "203.0.113.8"}
        assert http(public + url, headers=visitor)[0] == first
        feed = json.loads(http(public + "/stats/activity", headers=visitor)[0])
        assert all(j["entity_id"] is None and j["title"] is None for j in feed["jobs"])
    print("Previews · one cold call, eight readers, WebP, revalidation, restart, bad data, activity visibility")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, sql), stub.serve() as origin, tempfile.TemporaryDirectory() as folder:
        sql("CREATE DATABASE metadata")
        run(base, origin, folder, stub)
