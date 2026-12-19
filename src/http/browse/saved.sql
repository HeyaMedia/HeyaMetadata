-- Local navigation only. Use typed links and source IDs, never a title match.
-- Pick one language before counting or walking edges.
WITH RECURSIVE saved AS MATERIALIZED (
    SELECT DISTINCT ON (p.entity_id) p.entity_id AS id, e.kind, p.language
    FROM projection p JOIN entity e ON e.id=p.entity_id
    WHERE NOT e.retired
    ORDER BY p.entity_id,(p.language='en-US') DESC,(p.language='und') DESC,p.language
)
