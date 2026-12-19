, credits AS (
    SELECT s.id AS child_id, (l->>'entity_id')::uuid AS artist_id, l->>'title' AS name, s.kind
    FROM saved s JOIN projection p ON (s.id,s.language)=(p.entity_id,p.language)
    CROSS JOIN LATERAL jsonb_array_elements(p.links) l
    WHERE s.kind IN ('release_group','release','recording','work') AND l->>'entity_id' IS NOT NULL
      AND (l->>'relation'='artist_credit' OR
        (s.kind='work' AND l->>'relation'='artist' AND lower(l->>'role') IN ('composer','writer','lyricist','songwriter')))
), credited AS (
    -- A credited artist can have a local discography before a biography is fetched.
    SELECT e.id, min(c.name) AS name
    FROM credits c JOIN entity e ON c.artist_id=e.id AND e.kind='artist' AND NOT e.retired
    WHERE NOT EXISTS (SELECT 1 FROM saved WHERE id=e.id)
      AND (c.kind<>'work' OR NOT EXISTS (
          SELECT 1 FROM dependency d JOIN saved r ON r.id=d.source
          WHERE d.target=c.child_id AND r.kind='recording'))
    GROUP BY e.id
), nodes AS (
    SELECT id,kind,language,NULL::text AS credit FROM saved
    UNION ALL SELECT id,'artist',NULL,name FROM credited
)
