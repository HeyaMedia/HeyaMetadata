-- First bound the candidates by indexed IDs. The shared tree and family
-- queries then check the exact relationship names within this set.
WITH RECURSIVE root AS (
    SELECT id,kind FROM entity WHERE id=$1 AND NOT retired
), series AS (
    SELECT split_part(c.value,'/',1) AS external,
           CASE WHEN r.kind LIKE 'anime%' THEN 'anime' ELSE 'tv' END AS kind
    FROM root r JOIN claim c ON c.entity_id=r.id
    WHERE (r.kind IN ('tv','anime') AND c.scheme='tmdb')
       OR (r.kind IN ('season','episode','anime_season','anime_episode') AND c.scheme='tmdb_order')
       OR (r.kind='anime_season' AND c.scheme='thexem_order')
), levels(kind,level) AS (
    VALUES ('artist',1),('release_group',2),('release',3),('recording',4),('work',5)
), music_scope(id,level,direction) AS (
    SELECT id,level,0 FROM root JOIN levels USING(kind)
    UNION
    -- Links can be stored on either endpoint. Once walking up (or down)
    -- never reverse direction and fan out through an artist's siblings.
    SELECT e.id,l.level,CASE WHEN l.level>w.level THEN 1 ELSE -1 END
    FROM music_scope w
    CROSS JOIN LATERAL (
        SELECT target AS id FROM dependency WHERE source=w.id
        UNION ALL SELECT source FROM dependency WHERE target=w.id
    ) adjacent
    JOIN entity e ON e.id=adjacent.id AND NOT e.retired
    JOIN levels l ON e.kind=l.kind
    WHERE ((w.direction>=0 AND l.level>w.level) OR (w.direction<=0 AND l.level<w.level))
      AND (e.kind='artist' OR EXISTS(SELECT FROM projection WHERE entity_id=e.id))
), scope AS (
    SELECT id FROM root
    UNION SELECT id FROM music_scope
    UNION SELECT c.entity_id FROM series s JOIN claim c
        ON c.kind=s.kind AND c.scheme='tmdb' AND c.value=s.external
    UNION SELECT c.entity_id FROM series s JOIN claim c
        ON s.kind='anime' AND c.kind='anime_season' AND c.scheme='thexem_order'
        AND split_part(c.value,'/',1)=s.external
    UNION SELECT c.entity_id FROM series s JOIN claim c
        ON c.scheme='tmdb_order' AND split_part(c.value,'/',1)=s.external
        AND c.kind IN (CASE WHEN s.kind='tv' THEN 'season' ELSE 'anime_season' END,
                       CASE WHEN s.kind='tv' THEN 'episode' ELSE 'anime_episode' END)
), saved AS MATERIALIZED (
    SELECT e.id,e.kind,p.language FROM scope k JOIN entity e ON e.id=k.id
    CROSS JOIN LATERAL (
        SELECT language FROM projection WHERE entity_id=k.id
        ORDER BY (language='en-US') DESC,(language='und') DESC,language LIMIT 1
    ) p WHERE NOT e.retired
)
