use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::support::{Postgres, Service};

const FAMILY: &str = concat!(
    include_str!("../../src/http/browse/scope.sql"),
    include_str!("../../src/http/browse/tree.sql"),
    include_str!("../../src/http/browse/family.sql"),
);
const DISCOGRAPHY: &str = include_str!("../../src/catalog/discography.sql");
const AVAILABILITY: &str = concat!(
    include_str!("../../src/http/browse/availability.sql"),
    "SELECT p.body->'watch' FROM subjects s JOIN projection p ON p.entity_id=s.id ORDER BY priority",
);
const LOAD: &str = r#"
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
"#;

fn scans<'a>(node: &'a Value, tables: &mut Vec<&'a str>) {
    if node["Node Type"] == "Seq Scan"
        && node["Actual Loops"].as_u64().unwrap_or_default() != 0
        && let Some(table @ ("projection" | "entity" | "dependency" | "claim")) =
            node["Relation Name"].as_str()
    {
        tables.push(table);
    }
    if let Some(children) = node["Plans"].as_array() {
        for child in children {
            scans(child, tables);
        }
    }
}

#[tokio::test]
#[ignore = "opt-in browse measurement, requires Docker and disposable PostgreSQL"]
async fn browse_query_scale() {
    let pg = Postgres::start("1536m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    db.sql_within(LOAD, Duration::from_secs(300)).await;
    assert_eq!(db.sql("SELECT count(*) FROM projection").await, "200000");
    println!("Created 200,000 synthetic projections");
    let ids = db
        .sql("SELECT md5(i::text)::uuid FROM generate_series(0,7) i ORDER BY i")
        .await;
    let ids = ids
        .lines()
        .map(|line| Uuid::parse_str(line).unwrap())
        .collect::<Vec<_>>();
    for (label, query, index, size) in [
        ("artist", FAMILY, 0, 3),
        ("recording", FAMILY, 2, 3),
        ("series", FAMILY, 3, 3),
        ("episode", FAMILY, 5, 3),
        ("movie", FAMILY, 7, 1),
        ("discography", DISCOGRAPHY, 0, 1),
        ("episode availability", AVAILABILITY, 5, 3),
    ] {
        let query = query.replace("$1", &format!("'{}'::uuid", ids[index]));
        let output = db
            .sql(&format!("EXPLAIN (ANALYZE,FORMAT JSON,TIMING OFF) {query}"))
            .await;
        let plan: Value = serde_json::from_str(&output).unwrap();
        let plan = &plan[0];
        assert_eq!(plan["Plan"]["Actual Rows"], size, "{label}");
        let mut full = Vec::new();
        scans(&plan["Plan"], &mut full);
        println!(
            "{label}: {size} rows, {:.2} ms, whole-table scans {full:?}",
            plan["Execution Time"].as_f64().unwrap()
        );
        assert!(full.is_empty(), "{label}: {full:?}");
    }
    let server = service.start("serve").await;
    let api = server.api();
    let paths = [0, 1, 2, 3, 5, 7].map(|index| format!("/catalog/{}", ids[index]));
    let start = Instant::now();
    let mut clients = JoinSet::new();
    for path in paths.into_iter().cycle().take(60) {
        let api = api.clone();
        clients.spawn(async move {
            assert!(
                api.get(&path, 200).await.text().contains("Fixture"),
                "{path}"
            );
        });
        if clients.len() == 8 {
            clients.join_next().await.unwrap().unwrap();
        }
    }
    while let Some(result) = clients.join_next().await {
        result.unwrap();
    }
    println!(
        "60 detail reads across 8 clients in {:.2}s",
        start.elapsed().as_secs_f64()
    );
    server.stop().await;
    assert_eq!(db.sql("SELECT count(*) FROM river_job").await, "0");
    assert_eq!(db.sql("SELECT head FROM stream").await, "0");
}
