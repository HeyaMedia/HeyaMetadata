-- $1 the kinds in scope: films, shows and anime, or music. Every genre among
-- them, with a title count and the art of its three most rated titles. One
-- projection per title, preferring English. Genres match case-insensitively;
-- the name shown is the most common spelling.
WITH chosen AS (
    SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,e.kind,p.body
    FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
        AND e.kind=ANY($1)
    WHERE jsonb_typeof(p.body->'genres')='array' AND p.body->'genres'<>'[]'::jsonb
    ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
), tagged AS (
    SELECT c.id,g AS name,lower(g) AS key,
        coalesce((SELECT max((r->>'votes')::bigint) FROM jsonb_array_elements(c.body->'ratings') r),0) AS votes,
        (SELECT coalesce(jsonb_agg(a),'[]'::jsonb) FROM (
            SELECT a FROM jsonb_array_elements(c.body->'artwork') a
            WHERE a->>'category' IN ('poster','movieposter','tvposter','cover','front','artistthumb','profile')
            ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 WHEN a->>'language' IS NULL THEN 1 ELSE 2 END,
                coalesce((a->>'likes')::bigint,0) DESC,(a->>'width')::bigint DESC NULLS LAST
            LIMIT 3) x) AS art
    FROM chosen c CROSS JOIN LATERAL jsonb_array_elements_text(c.body->'genres') g
    WHERE btrim(g)<>''
), ranked AS (
    SELECT *,row_number() OVER (PARTITION BY key ORDER BY (art<>'[]'::jsonb) DESC,votes DESC,id) AS n
    FROM tagged
)
SELECT mode() WITHIN GROUP (ORDER BY name) AS name,count(DISTINCT id) AS titles,
    coalesce(jsonb_agg(art ORDER BY n) FILTER (WHERE n<=3 AND art<>'[]'::jsonb),'[]'::jsonb) AS art
FROM ranked GROUP BY key
ORDER BY count(DISTINCT id) DESC,key
