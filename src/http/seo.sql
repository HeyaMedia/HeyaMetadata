-- $1 the kinds in one sitemap file, $2 and $3 the first and last record ID in
-- its range, $4 the most URLs a file may hold. Saved, unretired records in ID
-- order. Saved means a projection exists, so unsaved previews stay out.
-- Artists and groups with a mirror ($5) use the same IDs as their pages. lastmod stays empty
-- until catalog_change has an index on entity_id: without one, reading the
-- last change scans the whole change log for every file.
WITH page AS (
    SELECT e.id,e.kind FROM entity e
    WHERE e.id BETWEEN $2 AND $3 AND e.kind=ANY($1) AND NOT e.retired
      AND EXISTS(SELECT FROM projection p WHERE p.entity_id=e.id)
    ORDER BY e.id LIMIT $4
)
SELECT CASE WHEN pg_input_is_valid(m.value,'uuid') THEN m.value::uuid ELSE s.id END AS id
FROM page s
LEFT JOIN claim m ON (s.kind='artist' OR ($5 AND s.kind='release_group'))
    AND m.entity_id=s.id AND m.scheme='musicbrainz'
ORDER BY s.id
