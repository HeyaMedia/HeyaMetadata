-- $1 lowercased query, $2 its LIKE substring pattern, $3 its name key,
-- $4 its LIKE prefix pattern, $5 result limit.
-- Candidates come from the trigram index (substrings and near-miss words), plus
-- exact provider and record IDs. Exact, prefix and ID matches rank first, then
-- top-level records, then similarity.
WITH hits AS (
    SELECT entity_id FROM projection WHERE search_text(names) LIKE $2
    UNION SELECT entity_id FROM projection WHERE $1 <% search_text(names)
    UNION SELECT entity_id FROM claim WHERE lower(value)=$1
    UNION SELECT id FROM entity WHERE id::text=$1
), best AS (
    SELECT DISTINCT ON (p.entity_id) p.entity_id,e.kind,p.language,p.names,p.body
    FROM hits h JOIN entity e ON e.id=h.entity_id AND NOT e.retired
        AND e.kind IN ('movie','tv','anime','artist','person')
    JOIN projection p ON p.entity_id=h.entity_id
    ORDER BY p.entity_id,(p.language='en-US') DESC,p.language
), scored AS (
    SELECT b.*,
        CASE WHEN $1=ANY(b.names) OR $3=ANY(b.names) THEN 3
             WHEN EXISTS(SELECT 1 FROM unnest(b.names) n WHERE n LIKE $4) THEN 2
             WHEN search_text(b.names) LIKE $2 THEN 1 ELSE 0 END
        + CASE WHEN b.kind IN ('movie','tv','anime','artist','person','collection') THEN 1.2
               WHEN b.kind IN ('release_group','season','anime_season') THEN .5 ELSE 0 END
        + word_similarity($1,search_text(b.names))
        + CASE WHEN b.entity_id::text=$1 OR EXISTS(SELECT 1 FROM claim c
              WHERE c.entity_id=b.entity_id AND lower(c.value)=$1) THEN 4 ELSE 0 END AS score
    FROM best b
)
SELECT s.entity_id AS id,s.kind,s.score::float8 AS score,s.body->>'title' AS title,left(s.body->>'date',4) AS year,
    -- Child records name their show, artist or album for context.
    CASE WHEN s.kind NOT IN ('movie','tv','anime','artist','person','collection') THEN (
        SELECT pp.body->>'title' FROM dependency d
        JOIN entity pe ON pe.id=d.source AND NOT pe.retired
            AND pe.kind IN ('artist','tv','anime','season','anime_season','release_group','release')
        JOIN projection pp ON pp.entity_id=d.source
        WHERE d.target=s.entity_id
        ORDER BY (pe.kind IN ('artist','tv','anime')) DESC,(pp.language=s.language) DESC,d.source
        LIMIT 1) END AS context,
    coalesce((SELECT jsonb_agg(a) FROM (
        SELECT a FROM jsonb_array_elements(s.body->'artwork') a
        WHERE a->>'category' IN ('poster','movieposter','tvposter','still','front','cover','profile','artistthumb')
        ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 WHEN a->>'language' IS NULL THEN 1 ELSE 2 END,
            coalesce((a->>'likes')::bigint,0) DESC,(a->>'width')::bigint DESC NULLS LAST
        LIMIT 4) art),'[]'::jsonb) AS art
FROM scored s
ORDER BY s.score DESC,lower(s.body->>'title'),s.entity_id
LIMIT $5
