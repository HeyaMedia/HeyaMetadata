-- $1 the kinds in scope. Every genre among their saved titles, once, spelled
-- the most common way, as the genres page names it. One projection per title,
-- preferring English.
WITH chosen AS (
    SELECT DISTINCT ON (p.entity_id) p.body
    FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
        AND e.kind=ANY($1)
    WHERE jsonb_typeof(p.body->'genres')='array' AND p.body->'genres'<>'[]'::jsonb
    ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
)
SELECT mode() WITHIN GROUP (ORDER BY g) AS name
FROM chosen CROSS JOIN LATERAL jsonb_array_elements_text(body->'genres') g
WHERE btrim(g)<>''
GROUP BY lower(g)
