"""Exercise catalogue coverage and reviewed backfill with disposable local data."""

import json
import tempfile
from pathlib import Path
from uuid import UUID, uuid4

from acceptance import Service, postgres
from catalog import Stub


def quoted(value):
    return "'" + value.replace("'", "''") + "'"


def jsonb(value):
    return quoted(json.dumps(value)) + "::jsonb"


class Fixture:
    def __init__(self, sql):
        self.sql = sql
        self.refs = {}

    def entity(self, kind, claims, *, retired=False):
        uid = str(UUID(int=len(self.refs) + 1))
        self.refs[uid] = (kind, claims)
        self.sql(
            f"INSERT INTO entity (id,kind,retired) VALUES ('{uid}','{kind}',{retired});"
            "INSERT INTO claim (entity_id,kind,scheme,value) VALUES "
            + ",".join(
                f"('{uid}','{kind}','{scheme}',{quoted(value)})"
                for scheme, value in claims.items()
            )
        )
        return uid

    def link(self, uid, relation, scheme=None, **extra):
        kind, claims = self.refs[uid]
        scheme = scheme or next(iter(claims))
        return dict(
            relation=relation, title="Synthetic " + kind, entity_id=uid,
            target=dict(kind=kind, scheme=scheme, value=claims[scheme]), **extra,
        )

    def project(self, uid, links=(), *, artwork=(), language="en-US", detail=None, metrics=None):
        kind, claims = self.refs[uid]
        body = dict(
            ids=claims, title=f"Synthetic {kind} {language}", artwork=list(artwork),
            detail=dict(kind=kind, data=detail or {}), metrics=metrics or {},
        )
        self.sql(
            "INSERT INTO projection(entity_id,language,revision,body,links,names) "
            f"VALUES ('{uid}','{language}',1,{jsonb(body)},{jsonb(list(links))},ARRAY[]::text[])"
        )
        for link in links:
            if target := link.get("entity_id"):
                self.sql(
                    f"INSERT INTO dependency(source,target) VALUES ('{uid}','{target}') ON CONFLICT DO NOTHING"
                )

    def observation(self, uid, provider, external, state, *, language="en-US", facts=None):
        kind, _ = self.refs[uid]
        error = "'provider_disabled'" if state == "failed" else "NULL"
        revision, document = (1, jsonb(facts or {})) if state == "ready" else (0, "NULL")
        self.sql(
            "INSERT INTO source_record(provider,kind,external,language,entity_id,generation,"
            "requested_by,state,deadline,fresh_until,error_code,revision,document) VALUES "
            f"('{provider}','{kind}',{quoted(external)},'{language}','{uid}',gen_random_uuid(),"
            f"'{UUID(int=0)}','{state}',now()+interval '10 minutes',now()-interval '2 days',"
            f"{error},{revision},{document})"
        )


def run(server, sql, stub):
    def cli(*args):
        return json.loads(server.cli("catalog", *args))

    def coverage(*args):
        return cli("coverage", *args)

    def plan(uid, *providers, limit=100):
        flags = [part for provider in providers for part in ("--provider", provider)]
        return cli("coverage-plan", "--id", uid, "--limit", str(limit), *flags)

    def gap(report, name):
        return next(row for row in report["gaps"] if row["gap"] == name)

    def snapshot():
        return sql(
            "SELECT (SELECT count(*) FROM river_job), (SELECT head FROM stream),"
            " (SELECT count(*) FROM source_record), (SELECT count(*) FROM entity),"
            " (SELECT count(*) FROM projection)"
        )

    fixture = Fixture(sql)
    entity, project, link, observation = fixture.entity, fixture.project, fixture.link, fixture.observation

    tv = entity("tv", {"tmdb": "910001", "tvdb": "441"})
    special = entity("season", {"tmdb_order": "910001/0"})
    season = entity("season", {"tmdb_order": "910001/1"})
    episodes = [entity("episode", {"tmdb_order": f"910001/1/{n}"}) for n in range(1, 7)]
    wrong_season = entity("episode", {"tmdb_order": "910001/6/42"})
    tvdb = entity("episode", {"tvdb": "923"})
    retired = entity("episode", {"tmdb_order": "910001/1/7"}, retired=True)
    project(tv, [link(special, "season"), link(season, "season"), link(tvdb, "episode")])
    project(season, [link(ep, "episode") for ep in [*episodes, wrong_season, retired]])
    project(episodes[0])
    for n, state in enumerate(("failed", "missing", "ready", "queued"), start=3):
        observation(episodes[n - 1], "tmdb", f"910001/1/{n}", state)

    anime = entity("anime", {"tmdb": "910001", "tvdb": "442"})
    anime_native = entity("anime_season", {"tmdb_order": "910001/1"})
    anime_mapped = entity("anime_season", {"thexem_order": "910001/2"})
    anime_exact = entity("anime_episode", {"tmdb_order": "910001/1/2"})
    anime_mapped_only = entity("anime_episode", {"tmdb_order": "910001/1/9"})
    anime_absolute = entity("anime_episode", {"anidb": "923"})
    project(anime, [
        link(anime_native, "season"), link(anime_mapped, "season"),
        link(anime_absolute, "episode", placements=[dict(scheme="anidb", season=1, absolute="9", episode="9")]),
    ])
    project(anime_native, [link(anime_exact, "episode")])
    project(anime_mapped, [link(anime_exact, "episode"), link(anime_mapped_only, "episode")])
    sql(f"INSERT INTO imported_source(entity_id,provider,facts) VALUES ('{anime}','thexem','{{}}')")

    artist = entity("artist", {"musicbrainz": str(uuid4())})
    artist_mbid = str(uuid4())
    unlisted_artist = entity("artist", {"musicbrainz": artist_mbid, "deezer": "7100"})
    large_artist = entity("artist", {"musicbrainz": str(uuid4())})
    group = entity("release_group", {"musicbrainz": str(uuid4())})
    other_group = entity("release_group", {"musicbrainz": str(uuid4())})
    release = entity("release", {"musicbrainz": str(uuid4())})
    credited = entity("release", {"apple": "7101"})
    songs = entity("release", {"apple": "7102"})
    track = entity("recording", {"apple": "7103"})
    known_track = entity("recording", {"apple": "7104"})
    project(known_track, language="und")
    project(songs, [
        link(track, "store_track", position=1), link(track, "store_track", position=2),
        link(known_track, "store_track", position=3), link(tvdb, "store_track", position=4),
    ], language="und")
    project(artist, [link(group, "release_group"), link(other_group, "release_group")], language="und")
    project(unlisted_artist, language="und")
    observation(
        unlisted_artist, "musicbrainz", artist_mbid, "ready", language="und",
        facts=dict(title="Synthetic artist", ids=dict(musicbrainz=artist_mbid),
                   detail=dict(kind="artist", data={})),
    )
    project(large_artist, language="und", metrics={
        "musicbrainz.release_groups.through": 100, "musicbrainz.release_groups.total": 125,
    })
    project(group, [link(release, "release")], language="und")
    project(credited, [link(artist, "artist_credit")], language="und")

    movie = entity("movie", {"tmdb": "801"})
    other_movie = entity("movie", {"tmdb": "802", "imdb": "tt0133093", "wikidata": "Q17"})
    project(movie)
    project(other_movie, artwork=[dict(source="tmdb", path="/synthetic.jpg")])
    observation(other_movie, "tmdb", "802", "ready")
    observation(movie, "fanart", "801", "failed", language="und")

    before = snapshot()
    assert {row["domain"] for row in coverage()["entities"]} == {"anime", "movie", "music", "tv"}
    tv_report = coverage("--domain", "tv", "--id", tv, "--limit", "3")
    assert gap(tv_report, "season_metadata")["items"][0]["id"] == special
    episode_gap = gap(tv_report, "episode_detail")
    assert episode_gap["total"] == 7 and episode_gap["next_offset"] == 3, episode_gap
    assert all(row["domain"] == "tv" for row in tv_report["entities"])
    refs = {row["relation"]: row for row in tv_report["screen_references"]}
    assert (refs["season_episode"]["total"], refs["season_episode"]["with_detail"]) == (7, 1)
    assert refs["series_episode"]["scheme"] == "tvdb"
    assert gap(coverage("--id", tv, "--offset", "6"), "episode_detail")["items"][0]["id"] == tvdb
    exported = plan(tv, "tmdb")
    assert [row["id"] for row in exported["entries"]] == [special, episodes[1]], exported
    assert plan(tv, "tmdb", limit=1)["entries"] == exported["entries"][:1]

    anime_report = coverage("--domain", "anime", "--id", anime)
    assert {row["parent_scheme"] for row in anime_report["screen_references"]} == {None, "tmdb_order", "thexem_order"}
    assert next(row for row in anime_report["providers"] if row["provider"] == "thexem")["imported_sources"] == 1
    assert [row["id"] for row in plan(anime, "tmdb")["entries"]] == [anime_exact]

    music = coverage("--domain", "music", "--id", artist)
    assert gap(coverage("--id", songs), "recording_detail")["total"] == 1
    tracks = plan(songs, "apple")["entries"]
    assert len(tracks) == 1 and tracks[0]["id"] == track
    assert tracks[0]["source"] == dict(kind="recording", provider="apple", external="7103", language="und")
    assert gap(music, "album_editions")["items"][0]["id"] == other_group
    assert {row["id"] for row in gap(music, "album_track_detail")["items"]} == {release, credited}
    assert {row["id"] for row in plan(artist, "musicbrainz", "apple")["entries"]} == {
        artist, release, credited, other_group,
    }
    empty_music = coverage("--id", unlisted_artist)
    assert gap(empty_music, "artist_discography")["items"][0]["id"] == unlisted_artist
    assert gap(empty_music, "artist_release_groups")["total"] == 1
    assert plan(unlisted_artist, "deezer")["entries"][0]["source"]["external"] == "7100/albums"
    artist_plan = plan(unlisted_artist, "musicbrainz")
    assert [row["section"] for row in artist_plan["entries"]] == ["release_groups"]
    assert any(row["section"] == "release_groups:100" for row in plan(large_artist, "musicbrainz")["entries"])

    movie_report = coverage("--domain", "movie")
    assert [row["id"] for row in gap(movie_report, "artwork")["items"]] == [movie]
    providers = {row["provider"]: row for row in movie_report["providers"]}
    assert providers["tmdb"]["saved_entities"] == providers["tmdb"]["artwork_entities"] == 1
    assert providers["fanart"]["failed"] == 1
    assert not plan(movie, "fanart")["entries"]
    assert gap(movie_report, "provider_fanart")["total"] == 1
    assert {row["section"] for row in plan(other_movie, "wikidata", "omdb", "fanart")["entries"]} == {
        "wikidata", "ratings", "artwork",
    }
    assert plan(tv, "tvdb")["entries"][0]["source"]["external"] == "441"
    sql("UPDATE provider_gate SET blocked_until=now()+interval '10 minutes' WHERE provider='tvdb'")
    assert not plan(tv, "tvdb")["entries"]
    sql("UPDATE provider_gate SET blocked_until=NULL WHERE provider='tvdb'")
    assert plan(tv, "fanart")["entries"][0]["source"]["external"] == "441"
    assert plan(anime, "fanart")["entries"][0]["source"]["external"] == "442"
    assert plan(artist, "fanart")["entries"][0]["gap"] == "artwork"
    paused_review = plan(tv, "fanart")
    observed_review = plan(anime, "fanart")
    sql("UPDATE provider_gate SET paused=true WHERE provider='fanart'")
    assert not plan(tv, "fanart")["entries"]
    assert coverage("--id", movie)["providers"][0]["paused"] is True
    server.cli("catalog", "coverage", "--domain", "anime", "--id", tv, success=False)
    server.cli("catalog", "coverage-plan", "--id", tv, "--limit", "101", "--provider", "tmdb", success=False)
    server.cli("catalog", "coverage-plan", "--id", tv, "--limit", "1", success=False)
    assert snapshot() == before and not stub.calls

    base = "/3/tv/910001/season"
    stub.routes[base + "/0"] = dict(
        id=9910, show_id=910001, season_number=0, name="Synthetic specials",
        episodes=[dict(season_number=0, episode_number=9, name="New reference")],
    )
    stub.routes[base + "/1/episode/2"] = dict(
        id=9922, show_id=910001, season_number=1, episode_number=2, name="Synthetic episode",
    )
    def releases(query):
        assert query["artist"] == [artist_mbid] and query["offset"] == ["0"]
        return {
            "release-group-count": 1, "release-group-offset": 0, "release-groups": [{
                "id": str(uuid4()), "title": "Synthetic album",
                "artist-credit": [{"name": "Synthetic artist", "artist": {"id": artist_mbid}}],
            }],
        }

    stub.routes["/ws/2/release-group"] = releases
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "reviewed.json"

        def seed(data):
            path.write_text(json.dumps(data))
            return cli("seed", str(path))

        assert seed(paused_review) == {"paused": 1}
        observation(anime, "fanart", "442", "missing", language="und")
        assert seed(observed_review) == {"skipped": 1}
        assert seed(dict(exported, owner=anime)) == {"skipped": 2}
        tampered = json.loads(json.dumps(exported))
        tampered["entries"] = tampered["entries"][:1]
        tampered["entries"][0]["source"]["external"] = "910001/1"
        assert seed(tampered) == {"skipped": 1}
        path.write_text(json.dumps(exported))
        server.cli("catalog", "--language", "da-DK", "seed", str(path), success=False)
        with server.run("worker"):
            assert seed(exported) == {"ready": 2}
            assert seed(exported) == {"skipped": 2}
            assert seed(artist_plan) == {"ready": 1}
            assert seed(artist_plan) == {"skipped": 1}
        assert seed([{"kind": "episode", "scheme": "tmdb_order", "ids": ["910001/1/2"]}]) == {"ready": 1}
    assert stub.calls == {base + "/0": 1, base + "/1/episode/2": 1, "/ws/2/release-group": 1}, stub.calls
    assert all(row["gap"] != "artist_release_groups" for row in coverage("--id", unlisted_artist)["gaps"])
    assert plan(tv, "tmdb")["entries"][0]["source"]["external"] == "910001/0/9"
    print("Coverage · scoped metrics, exact bounded plans, review, replay, and local worker calls passed")


if __name__ == "__main__":
    stub = Stub()
    with postgres() as (dsn, sql), stub.serve() as origin:
        server = Service("heya-metadata", dsn + "/postgres", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        server.cli("migrate")
        run(server, sql, stub)
