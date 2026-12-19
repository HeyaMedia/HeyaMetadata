-- Prefer exact data, then the native season, then the series. A mapped
-- anime part always comes from TMDb season 1, even when labeled season 2+.
WITH address AS (
    SELECT c.scheme, c.value,
        CASE WHEN c.kind IN ('anime_season','anime_episode') THEN 'anime' ELSE 'tv' END AS series_kind
    FROM claim c JOIN entity child ON child.id=c.entity_id AND NOT child.retired
    WHERE c.entity_id=$1 AND c.kind IN ('season','episode','anime_season','anime_episode')
      AND c.scheme IN ('tmdb_order','thexem_order')
), subjects AS (
    SELECT id,0 AS priority FROM entity WHERE id=$1 AND NOT retired
    UNION ALL
    SELECT season.id,1 FROM address a
    JOIN claim sc ON sc.kind=CASE WHEN a.series_kind='anime' THEN 'anime_season' ELSE 'season' END
      AND sc.scheme='tmdb_order' AND sc.value=split_part(a.value,'/',1)||'/'||
          CASE WHEN a.scheme='thexem_order' THEN '1' ELSE split_part(a.value,'/',2) END
    JOIN entity season ON season.id=sc.entity_id AND NOT season.retired AND season.id<>$1
    UNION ALL
    SELECT root.id,2 FROM address a
    JOIN claim series ON series.scheme='tmdb' AND series.value=split_part(a.value,'/',1)
        AND series.kind=a.series_kind
    JOIN entity root ON root.id=series.entity_id AND NOT root.retired
)
