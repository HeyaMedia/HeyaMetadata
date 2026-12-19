-- $1 a genre in lower case, $2 the kinds in scope, $3 and $4 the limit and
-- offset. Published titles in it, one projection each, the most rated first. Seasons and episodes repeat their
-- show's genres, so only top-level kinds are in scope.
WITH hits AS (
    SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,e.kind,p.body
    FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
        AND e.kind=ANY($2)
    WHERE jsonb_typeof(p.body->'genres')='array'
      AND EXISTS(SELECT 1 FROM jsonb_array_elements_text(p.body->'genres') g WHERE lower(g)=$1)
    ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
)
SELECT h.id,h.kind,h.body->>'title' AS title,left(h.body->>'date',4) AS year,
    nullif(h.body->>'date','') AS sort_date,h.body->'detail' AS detail,
    h.body->>'overview' AS overview,h.body->'genres' AS genres,h.body->'ratings' AS ratings,
    coalesce((SELECT jsonb_agg(a) FROM (
        SELECT a FROM jsonb_array_elements(h.body->'artwork') a
        WHERE a->>'category' IN ('poster','movieposter','tvposter','still','front','cover','profile','artistthumb')
        ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 WHEN a->>'language' IS NULL THEN 1 ELSE 2 END,
            coalesce((a->>'likes')::bigint,0) DESC,(a->>'width')::bigint DESC NULLS LAST
        LIMIT 4) art),'[]'::jsonb) AS art,
    (SELECT count(*) FROM (SELECT provider FROM source_record WHERE entity_id=h.id AND document IS NOT NULL
        UNION SELECT provider FROM imported_source WHERE entity_id=h.id) s) AS providers,
    count(*) OVER () AS total
FROM hits h
ORDER BY coalesce((SELECT max((r->>'votes')::bigint) FROM jsonb_array_elements(h.body->'ratings') r),0) DESC,
    lower(h.body->>'title'),h.id
LIMIT $3 OFFSET $4
