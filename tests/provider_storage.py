"""Test direct provider publication in isolated PostgreSQL and ClickHouse databases."""
import json
from pathlib import Path
import tempfile

from catalog import Api, Service, Stub, eventually, postgres, sample


def run(base, sql, settings, query):
    sql("CREATE DATABASE source_test")
    query("CREATE DATABASE source_test")
    service = Service("heya-metadata", base + "/source_test", **settings,
                      HEYA_METADATA_CLICKHOUSE_DATABASE="source_test",
                      HEYA_METADATA_CATALOG_STORAGE="clickhouse")
    cli = service.cli
    cli("migrate")
    cli("archive", "enable")
    token = cli("client", "add", "source-test").strip()

    def pg(statement):
        return sql(statement, "source_test")

    stub = Stub()
    stub.routes["/3/movie/77"] = {
        "id": 77, "title": "Synthetic", "original_language": "en",
        "translations": {"translations": [{"iso_639_1": "da", "iso_3166_1": "DK",
                                             "data": {"title": "Dansk", "overview": "En film."}}]}}
    stub.routes["/3/tv/1200"] = sample("series-1200.synthetic.json")
    with stub.serve() as origin, tempfile.TemporaryDirectory() as work:
        service.env["HEYA_METADATA_FIXTURE_ORIGIN"] = origin
        titles = Path(work) / "titles.xml"
        titles.write_text("""<animetitles><anime aid="16000"><title type="main" xml:lang="en">Expedition</title>
          <title type="official" xml:lang="ja">探検</title></anime></animetitles>""")
        sync = ("catalog", "sync-anime-titles", "--file", str(titles))
        cli(*sync)
        cli(*sync)
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            film = api.fetch("movie", {"tmdb": "77"})
            anime = api.fetch("anime", {"tmdb": "1200"})
            legacy = api.get("/v1/movies/tmdb/77")
        mappings = ("catalog", "import", anime, "anime_lists", str(Path(__file__).parent / "fixtures/cours.json"))
        cli(*mappings)
        assert pg("SELECT catalog_storage FROM service_identity") == "clickhouse"
        assert "Verified 3" in cli("archive", "verify")
        assert pg("""SELECT count(*) FROM source_record WHERE archive_id IS NULL
                     OR coalesce(facts,document) ?| ARRAY['title','titles','detail','links','descriptions']
                     OR (kind='movie' AND (document<>'{}' OR movie_sha IS NULL))""") == "0"
        assert pg("SELECT count(*) FROM imported_source WHERE archive_id IS NULL OR facts ? 'detail'") == "0"
        assert pg("SELECT count(*) FROM anidb_title") == "0"
        assert query("SELECT count() FROM source_test.heya_movie FINAL") == "1"
        assert query("SELECT count() FROM source_test.heya_anidb_title") == "2"
        assert query("SELECT count() FROM source_test.heya_evidence FINAL") == "3"
        choices = json.loads(cli("catalog", "anime-titles", "探検"))
        assert choices[0]["title"] == "Expedition" and choices[0]["series"] == [anime]
        for entity in (film, anime):
            cli("catalog", "rebuild", entity)
        cli(*mappings)
        assert pg("SELECT revision FROM imported_source") == "1"
        entry = Path(work) / "entry.xml"
        entry.write_text('<anime id="16000"><type>TV Series</type><titles><title type="main">One</title></titles></anime>')
        cli("catalog", "import", anime, "anidb", str(entry))
        assert pg("SELECT facts='{}' AND archive_id IS NOT NULL FROM imported_source WHERE provider='anidb'") == "t"
        titles.write_text(titles.read_text().replace("Expedition", "New expedition"))
        cli(*sync)
        assert json.loads(cli("catalog", "anime-titles", "探検"))[0]["title"] == "New expedition"
        titles.write_text("<animetitles>")
        cli(*sync, success=False)
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            assert api.get("/v1/movies/tmdb/77") == legacy
            assert api.get("/v1/catalog/" + film + "?language=da")["record"]["title"] == "Dansk"
            assert api.get("/v1/catalog/" + film + "/sources")["sources"][0]["observed_title"] == "Synthetic"
            assert api.get("/v1/catalog/" + anime + "/links?relation=cour")["links"][1]["external_ids"]["anilist"] == "12001"
            # Identical refreshes retain the pointer and the movie ETag.
            pg("UPDATE source_record SET fresh_until=now() WHERE kind='movie'")
            receipt = api.post("/v1/movies/tmdb/77/ensure", code=202)
            eventually(lambda: api.get("/v1/requests/" + receipt["request_id"])["state"] == "ready")
            assert api.get("/v1/movies/tmdb/77") == legacy
            assert query("SELECT count() FROM source_test.heya_movie FINAL") == "1"
            stub.routes["/3/movie/78"] = {"id": 78, "title": "New", "original_language": "en"}
            second = api.fetch("movie", {"tmdb": "78"})
            assert api.get("/v1/movies/tmdb/78")["movie"]["title"] == "New"
            observation = json.loads(cli("archive", "evidence", second))[0]["body"]
            assert observation["title"] == "New"
            assert json.loads(cli("archive", "get", "tmdb", second, "--normalized")) == observation
            assert pg("SELECT movie_sha IS NOT NULL AND document='{}' FROM source_record WHERE external='78'") == "t"
            stub.routes["/3/movie/78"]["title"] = "Updated"
            pg("UPDATE source_record SET fresh_until=now() WHERE external='78'")
            receipt = api.post("/v1/movies/tmdb/78/ensure", code=202)
            eventually(lambda: api.get("/v1/requests/" + receipt["request_id"])["state"] == "ready")
            changed = api.get("/v1/movies/tmdb/78")
            assert changed["revision"] == 2 and changed["movie"]["title"] == "Updated"
            assert api.get("/v1/catalog/" + second)["record"]["title"] == "Updated"
        endpoint = service.env["HEYA_METADATA_CLICKHOUSE_URL"]
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = "http://127.0.0.1:1"
        cli("movie", "get", "77", success=False)
        cli("catalog", "rebuild", film, success=False)
        service.env["HEYA_METADATA_CLICKHOUSE_URL"] = endpoint
        assert json.loads(cli("movie", "get", "77")) == legacy
        for table, field, condition in [("source_record", "archive_sha", "external='77'"),
                                        ("source_record", "movie_sha", "external='77'"),
                                        ("imported_source", "archive_sha", "provider='anidb'"),
                                        ("anidb_title_sync", "archive_sha", "true")]:
            sha = pg(f"SELECT encode({field},'hex') FROM {table} WHERE {condition}")
            pg(f"UPDATE {table} SET {field}=sha256('wrong'::bytea) WHERE {condition}")
            cli("archive", "verify", success=False)
            assert pg("SELECT count(*) FROM source_record WHERE archive_id IS NULL") == "0"
            pg(f"UPDATE {table} SET {field}=decode('{sha}','hex') WHERE {condition}")
        assert "Verified 5" in cli("archive", "verify")
        print("Provider storage · direct writes, refresh, movies, imports, title lookup and checksums")


if __name__ == "__main__":
    from columnar import clickhouse

    with postgres(storage="512m") as (base, sql), clickhouse() as (settings, query):
        run(base, sql, settings, query)
