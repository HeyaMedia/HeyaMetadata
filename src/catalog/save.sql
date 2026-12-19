-- Store only the language-specific text alongside the shared links and details.
-- A verified Wikidata label may fill a missing name, but never overrides
-- a provider's localized title or supplies a biography.
WITH base AS MATERIALIZED (SELECT catalog_translations($1,$2) AS texts),
labels AS (
    SELECT coalesce(jsonb_object_agg(t.key, coalesce(base.texts->t.key,'{}'::jsonb)
        || jsonb_build_object('title',jsonb_build_object('source','wikidata','value',t.value))),
        '{}'::jsonb) AS additions
    FROM base JOIN source_record s ON s.entity_id=$1
        AND s.provider='wikidata' AND s.document IS NOT NULL
    CROSS JOIN LATERAL jsonb_each_text(s.document->'titles') t
    WHERE catalog_text(base.texts,t.key,'title') IS NULL
)
INSERT INTO projection(entity_id,language,revision,body,links,names,localized)
SELECT $1,$2,1,$3,$4,$5,base.texts || labels.additions FROM base CROSS JOIN labels
ON CONFLICT(entity_id,language) DO UPDATE SET revision=projection.revision+1,
    body=excluded.body,links=excluded.links,names=excluded.names,localized=excluded.localized
WHERE (projection.body,projection.links,projection.localized)
    IS DISTINCT FROM (excluded.body,excluded.links,excluded.localized)
RETURNING revision
