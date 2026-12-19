-- Match the local browser's preferred edition and genre-filtered top level.
WITH saved AS (
    SELECT DISTINCT ON (p.entity_id) p.entity_id AS id, e.kind, p.body
    FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
    WHERE e.kind=ANY($1) AND jsonb_typeof(p.body->'genres')='array'
        AND p.body->'genres'<>'[]'::jsonb
    ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
)
