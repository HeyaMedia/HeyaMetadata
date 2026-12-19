"""Translation selection and propagation using only local, synthetic data."""

from urllib import request

from catalog import Api, Service, Stub, mbid, postgres
from acceptance import http


def translation(tag, **fields):
    language, region = tag.split("-")
    return {"iso_639_1": language, "iso_3166_1": region, "data": fields}


def page(api, uid, query=""):
    return http(api.base + "/catalog/" + uid + query)[0].decode()


def movie(api, stub, sql, cli):
    danish = translation("da-DK", title="Blomst", overview="En dansk tekst.")
    stub.routes["/3/movie/77"] = {
        "id": 77,
        "title": "Flower",
        "overview": "English plot.",
        "original_title": "花",
        "original_language": "ja",
        "translations": {
            "translations": [
                danish,
                translation("ja-JP", overview="映画のあらすじ。"),
                translation("fr-FR", overview="Une fleur."),
                translation("zh-TW", title="花兒"),
                translation("sv-SE", title=" ", overview=""),
            ]
        },
    }
    uid = api.fetch("movie", {"tmdb": "77"})
    path = "/v1/catalog/" + uid
    before = stub.calls.copy(), sql("SELECT count(*) FROM river_job")
    english, headers = api.send(path)
    assert english["record"]["title"] == "Flower"
    assert english["available_languages"] == ["da-DK", "en-US", "fr-FR", "ja-JP", "zh-TW"]
    localized, other = api.send(path + "?language=DA-dk", headers={"If-None-Match": headers["ETag"]})
    assert other["ETag"] != headers["ETag"]
    api.get(path + "?language=da", code=304, headers={"If-None-Match": other["ETag"]})
    assert localized["revision"] == english["revision"]
    rec = localized["record"]
    assert rec["language"] == "en-US" and rec["title"] == "Blomst" and rec["overview"] == "En dansk tekst."
    assert "Flower" in rec["aliases"] and rec["title"] not in rec["aliases"]
    assert rec["evidence"]["overview"]["language"] == "da-DK"
    assert api.get(path + "/sources?language=da")["result"] == localized
    assert api.get("/v1/search?q=flower&language=da")[0]["title"] == "Blomst"
    ja = api.get(path + "?language=ja")["record"]
    assert (ja["title"], ja["overview"]) == ("花", "映画のあらすじ。")
    assert ja["evidence"]["title"]["language"] == "ja"
    french = api.get(path + "?language=fr-CA")["record"]
    assert french["title"] == "Flower" and french["overview"] == "Une fleur."
    assert french["evidence"]["title"]["language"] == "en-US"
    assert french["evidence"]["overview"]["language"] == "fr-FR"
    assert api.get(path + "?language=zh-CN")["record"]["title"] == "Flower"
    assert api.get(path + "?language=zh-HK")["record"]["title"] == "花兒"
    api.get(path + "?language=zz-XX", code=400)

    html = page(api, uid, "?lang=da&tab=overview")
    assert 'class="locales"' in html and 'name="lang"' in html
    assert 'value="da" selected' in html and 'value="sv"' not in html
    assert 'name="tab" value="overview"' in html and "En dansk tekst." in html
    assert "?lang=da&amp;tab=sources" in html
    # Each saved language is its own page for search engines.
    assert f'<link rel="canonical" href="https://heya.media/catalog/{uid}?lang=da">' in html
    assert f'hreflang="x-default" href="https://heya.media/catalog/{uid}"' in html
    assert '<html lang="da">' in html
    # Old addresses move to the short form, and English needs none.
    with request.urlopen(api.base + "/catalog/" + uid + "?language=da-DK&tab=overview") as response:
        assert response.url == api.base + "/catalog/" + uid + "?lang=da&tab=overview"
    with request.urlopen(api.base + "/catalog/" + uid + "?language=en-US") as response:
        assert response.url == api.base + "/catalog/" + uid
    assert 'lang="da-DK" dir="auto"' in html
    french_sources = page(api, uid, "?language=fr&tab=sources")
    assert "Language · Overview only" in french_sources and 'name="tab" value="sources"' in french_sources
    assert "English plot." in page(api, uid)
    assert 'name="region" value="FR"' in page(api, uid, "?language=da&region=fr")
    assert (stub.calls, sql("SELECT count(*) FROM river_job")) == before

    # Only the translated description changes. Clients of the original edition
    # must hear about it even though no separate Danish edition was published.
    cursor = api.get("/v1/changes")
    batch = {"language": "da", "items": [{"id": uid, "language": "en-US", "revision": english["revision"]}]}
    assert api.post("/v1/batch", batch)[0]["state"] == "unchanged"
    danish["data"]["overview"] = "Ændret tekst."
    sql("UPDATE source_record SET fresh_until=now() WHERE provider='tmdb'")
    api.wait(api.post(path + "/ensure", code=202))
    refreshed = api.get(path + "?language=da", headers={"If-None-Match": other["ETag"]})
    assert refreshed["record"]["overview"] == "Ændret tekst."
    assert api.get(path)["record"] == english["record"]
    assert refreshed["revision"] == english["revision"] + 1
    assert api.post("/v1/batch", batch)[0]["state"] == "changed"
    cli("catalog", "rebuild", uid)
    changes = api.get(f"/v1/changes?stream_id={cursor['stream_id']}&after={cursor['head']}")["changes"]
    assert len(changes) == 1 and changes[0]["action"] == "upsert"
    assert changes[0]["language"] == "en-US" and changes[0]["revision"] == refreshed["revision"]
    assert sql("SELECT count(*) FROM projection") == "1"
    assert stub.calls["/3/movie/77"] == 2


def series(api, stub):
    stub.routes["/3/tv/58"] = {
        "id": 58,
        "name": "TV show",
        "translations": {"translations": [translation("da-DK", name="Serie")]},
        "external_ids": {"tvdb_id": 58},
    }
    stub.routes["/v4/series/58/extended"] = {
        "data": {
            "id": 58,
            "name": "TV show",
            "episodes": [{"id": 59, "seasonNumber": 1, "number": 1}],
        }
    }
    uid = api.fetch("tv", {"tmdb": "58"})
    api.wait(api.post("/v1/catalog/" + uid + "/ensure?section=tvdb", code=202))
    html = page(api, uid, "?language=da")
    assert '?lang=da&amp;order=tvdb&amp;season=1#details' in html
    order = page(api, uid, "?lang=da&order=tvdb&season=1")
    assert '?lang=da#details' in order and 'name="order" value="tvdb"' in order
    assert 'name="season" value="1"' in order
    assert '?lang=da&amp;tab=sources&amp;order=tvdb&amp;season=1' in order


def music(api, stub):
    for n, aliases in [(1, [{"name": "花", "locale": "ja", "primary": True}]), (2, [])]:
        stub.routes["/ws/2/release-group/" + mbid(n)] = {
            "id": mbid(n),
            "title": "Album",
            "primary-type": "Album",
            "aliases": aliases + [{"name": "Fleur", "locale": "fr", "primary": False}],
        }
        uid = api.fetch("release_group", {"musicbrainz": mbid(n)})
        album = api.get("/v1/catalog/" + uid + "?language=ja")
        assert album["record"]["language"] == "und"
        assert album["available_languages"] == (["ja-JP"] if aliases else [])
        assert album["record"]["title"] == ("花" if aliases else "Album")
        assert ('class="locales"' in page(api, uid)) == bool(aliases)

    # A translated English title can coexist with an untagged original.
    stub.routes["/ws/2/release-group/" + mbid(3)] = {
        "id": mbid(3),
        "title": "残夢",
        "primary-type": "Album",
        "aliases": [{"name": "Zanmu", "locale": "en", "primary": True}],
        "relations": [{"url": {"resource": "https://www.wikidata.org/wiki/Q876"}}],
    }
    uid = api.fetch("release_group", {"musicbrainz": mbid(3)})
    path = "/v1/catalog/" + uid
    album = api.get(path)
    assert album["available_languages"] == ["en-US", "und"] and album["record"]["title"] == "Zanmu"
    assert api.get(path + "?language=und")["record"]["title"] == "残夢"
    assert "Original title" in page(api, uid)
    assert 'value="und" selected' in page(api, uid, "?language=und")
    api.post(path + "/ensure?language=und", code=400)
    # A verified title replaces the untagged choice. A conflicting English
    # label cannot replace a primary MusicBrainz alias. Nicknames are search-only.
    stub.routes["/wiki/Special:EntityData/Q876.json"] = {
        "entities": {"Q876": {
            "id": "Q876",
            "type": "item",
            "labels": {"ja": {"value": "残夢"}, "en": {"value": "Other title"}},
            "aliases": {"da": [{"value": "Nickname"}]},
        }}
    }
    api.wait(api.post(path + "/ensure?section=wikidata", code=202))
    labeled = api.get(path)
    assert labeled["available_languages"] == ["en-US", "ja-JP"]
    assert labeled["record"]["title"] == "Zanmu" and "Nickname" in labeled["record"]["aliases"]
    assert api.get(path + "?language=ja")["record"]["title"] == "残夢"


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (base, execute), stub.serve() as origin:
        execute("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        token = service.cli("client", "add", "languages").strip()
        with service.run("serve") as host, service.run("worker"):
            api = Api(host, token)
            movie(api, stub, lambda query: execute(query, "metadata"), service.cli)
            series(api, stub)
            music(api, stub)
    print("Languages · per-item choices, independent fallback, ETags, album aliases and change delivery")
