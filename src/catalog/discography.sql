-- One artist, one language. Keep the provider links, and include releases
-- that credit this artist even if the embedded discography was truncated.
WITH artist AS (
    SELECT p.links FROM projection p JOIN entity e ON p.entity_id=e.id
    WHERE e.id=$1 AND e.kind='artist' AND NOT e.retired
    ORDER BY (language='und') DESC, (language='en-US') DESC, language LIMIT 1
), listed AS (
    SELECT (l->>'entity_id')::uuid AS id, l AS link
    FROM artist, jsonb_array_elements(links) l
    WHERE l->>'relation' IN ('release_group','store_release') AND l->>'entity_id' IS NOT NULL
), candidates AS (
    SELECT id FROM listed
    UNION SELECT source FROM dependency WHERE target=$1
), saved AS (
    -- With the archive, projection expands every document of the transaction
    -- on each read. Read it once here, never once per release.
    SELECT e.id,e.kind,p.body,p.links FROM (
        SELECT DISTINCT ON (entity_id) entity_id,body,links FROM projection
        WHERE entity_id IN (SELECT id FROM candidates)
        ORDER BY entity_id,(language='und') DESC,(language='en-US') DESC,language
    ) p JOIN entity e ON e.id=p.entity_id
    WHERE NOT e.retired AND e.kind IN ('release','release_group')
      AND (e.id IN (SELECT id FROM listed) OR
           p.links @> jsonb_build_array(jsonb_build_object('relation','artist_credit','entity_id',$1::uuid)))
), entries AS (
    SELECT * FROM listed
    UNION ALL
    SELECT id, jsonb_build_object(
        'entity_id',id,'relation',CASE WHEN kind='release_group' THEN 'release_group' ELSE 'editions' END,
        'title',body->>'title','date',body->>'date','source',body#>>'{evidence,title,source}',
        'role',coalesce(body#>>'{detail,data,secondary_types,0}',body#>>'{detail,data,primary_type}'),
        'image',(SELECT a->>'path' FROM jsonb_array_elements(body->'artwork') a
                 WHERE a->>'category' IN ('cover','front') LIMIT 1))
    FROM saved s WHERE NOT EXISTS (SELECT FROM listed WHERE listed.id=s.id)
)
SELECT l.link, s.body->'aliases' AS aliases, decision.bucket AS reviewed,
       s.body#>>'{detail,data,barcode}' AS barcode,
       -- An explicit album edge takes priority over spelling and release date.
       (SELECT (a->>'entity_id')::uuid FROM jsonb_array_elements(s.links) a
        WHERE a->>'relation'='album' AND (a->>'entity_id')::uuid IN (SELECT id FROM entries)
        LIMIT 1) AS parent,
       coalesce(s.body->'counts' ?| ARRAY['track','store_track'],false) AS tracks,
       -- Only a bounded prefix of already published tracks is used as evidence.
       (SELECT jsonb_agg(sample.item ORDER BY sample.ord) FROM (
            SELECT jsonb_build_array(t->>'title',t->'duration_ms') item,ord
            FROM jsonb_array_elements(s.links) WITH ORDINALITY AS r(t,ord)
            WHERE t->>'relation' IN ('track','store_track')
            ORDER BY ord LIMIT 32
       ) sample) AS sequence
FROM entries l LEFT JOIN saved s ON s.id=l.id
LEFT JOIN LATERAL (
    SELECT bucket FROM discography_decision
    WHERE artist=$1 AND member=l.id ORDER BY seq DESC LIMIT 1
) decision ON true
ORDER BY l.id,l.link->>'source',l.link->>'title'
