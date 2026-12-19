"""Profile the actual browse SQL in disposable PostgreSQL. No API keys or live data."""

import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from time import monotonic

from catalog import Service, postgres
from acceptance import http

SRC = Path(__file__).resolve().parents[1] / "src"
BROWSE = SRC / "http/browse"
FAMILY = "".join((BROWSE / name).read_text() for name in ("scope.sql", "tree.sql", "family.sql"))
DISCOGRAPHY = (SRC / "catalog/discography.sql").read_text()
AVAILABILITY = (BROWSE / "availability.sql").read_text() + """
    SELECT p.body->'watch' FROM subjects s JOIN projection p ON p.entity_id=s.id ORDER BY priority
"""


def load(sql):
    # Synthetic artist -> release -> recording and series -> season -> episode.
    # Include unrelated movie records. Use the same typed IDs and dependency
    # directions as publication, including reverse-only artist credits.
    sql("""
        CREATE TEMP TABLE ids AS SELECT i,md5(i::text)::uuid id,
          (ARRAY['artist','release','recording','tv','season','episode','movie','movie'])[i%8+1] kind
          FROM generate_series(0,199999) i;
        INSERT INTO entity (id,kind) SELECT id,kind FROM ids;
        INSERT INTO claim(kind,scheme,value,entity_id)
          SELECT kind,CASE WHEN kind='tv' THEN 'tmdb' ELSE 'tmdb_order' END,
            (1+i/8)::text || CASE kind WHEN 'tv' THEN '' WHEN 'season' THEN '/1' ELSE '/1/1' END,id
          FROM ids WHERE kind IN ('tv','season','episode');
        INSERT INTO dependency (source,target)
          SELECT id,md5((i + CASE WHEN kind='recording' THEN -1 ELSE 1 END)::text)::uuid
          FROM ids WHERE kind IN ('artist','recording','tv','season');
        INSERT INTO dependency (source,target)
          SELECT id,md5((i-1)::text)::uuid FROM ids WHERE kind='release';
        INSERT INTO projection (entity_id,language,revision,body,links,names)
          SELECT id,'und',1,
            jsonb_build_object('id',id,'language','und','title','Fixture '||i,'ids','{}'::jsonb,
              'aliases','[]'::jsonb,'genres','[]'::jsonb,'ratings','[]'::jsonb,'artwork','[]'::jsonb,
              'counts','{}'::jsonb,'evidence','{}'::jsonb,'policy',1,'detail',
              jsonb_build_object('kind',kind,'data',CASE
                 WHEN kind='season' THEN jsonb_build_object('series_id',(1+i/8)::text,'number',1)
                 WHEN kind='episode' THEN jsonb_build_object('series_id',(1+i/8)::text,'season',1,'episode',1)
                 WHEN kind='release' THEN '{"media":[]}'::jsonb
                 WHEN kind='recording' THEN '{"isrcs":[]}'::jsonb
                 ELSE '{}'::jsonb END)),
            CASE WHEN kind IN ('artist','release','recording','tv','season') THEN
              jsonb_build_array(jsonb_build_object('relation',CASE kind
                WHEN 'artist' THEN 'store_release' WHEN 'release' THEN 'artist_credit'
                WHEN 'recording' THEN 'release' WHEN 'tv' THEN 'season' ELSE 'episode' END,
                'title','Fixture', 'source','fixture',
                'entity_id',md5((i+CASE WHEN kind IN ('recording','release') THEN -1 ELSE 1 END)::text)::uuid))
            ELSE '[]'::jsonb END,ARRAY['fixture']
          FROM ids;
        ANALYZE entity; ANALYZE claim; ANALYZE projection; ANALYZE dependency;
    """)


def main():
    with postgres(storage="1536m") as (base, sql):
        service = Service("heya-metadata", base)
        service.cli("migrate")
        load(sql)
        assert sql("SELECT count(*) FROM projection") == "200000"
        print("Created 200,000 synthetic projections")
        ids = sql("SELECT md5(i::text)::uuid FROM generate_series(0,7) i").splitlines()
        for label, query, index, size in [
            ("artist", FAMILY, 0, 3), ("recording", FAMILY, 2, 3), ("series", FAMILY, 3, 3),
            ("episode", FAMILY, 5, 3), ("movie", FAMILY, 7, 1), ("discography", DISCOGRAPHY, 0, 1),
            ("episode availability", AVAILABILITY, 5, 3),
        ]:
            text = query.replace("$1", f"'{ids[index]}'::uuid")
            plan = json.loads(sql("EXPLAIN (ANALYZE,FORMAT JSON,TIMING OFF) " + text))[0]
            assert plan["Plan"]["Actual Rows"] == size, (label, plan["Plan"]["Actual Rows"])
            def scans(node):
                if node["Node Type"] == "Seq Scan" and node["Actual Loops"] and node.get("Relation Name") in (
                    "projection", "entity", "dependency", "claim"
                ):
                    yield node["Relation Name"]
                for child in node.get("Plans", []):
                    yield from scans(child)
            full = list(scans(plan["Plan"]))
            print(f"{label} · {size} rows, {plan['Execution Time']:.2f} ms, whole-table scans {full}")
            assert not full, (label, full)
        with service.run("serve", local_catalog=True) as host:
            paths = [f"{host}/catalog/{ids[i]}" for i in [0, 1, 2, 3, 5, 7]]
            start = monotonic()
            with ThreadPoolExecutor(max_workers=8) as clients:
                for body, headers in clients.map(http, paths * 10):
                    assert b"Fixture" in body
            print(f"60 detail reads across 8 clients in {monotonic()-start:.2f}s")
        assert sql("SELECT count(*) FROM river_job") == sql("SELECT head FROM stream") == "0"


if __name__ == "__main__":
    main()
