-- Apply the same locale and provider precedence as catalog_translations
-- to fields from the verified observations. The input lasts one statement.
WITH sources AS MATERIALIZED (
    SELECT * FROM jsonb_to_recordset($1) AS s(provider text,language text,external text,f jsonb)
), docs AS (
    SELECT * FROM sources WHERE provider<>'wikidata'
), offers AS (
    SELECT replace(t.key,'_','-') AS tag,field.name,d.provider,d.language,d.external,
           t.value AS value,field.priority
    FROM docs d
    CROSS JOIN LATERAL (VALUES
        ('title',d.f->'titles',1),
        ('overview',d.f->'descriptions',1),
        ('title',jsonb_build_object(d.language,d.f->>'title'),0),
        ('title',jsonb_build_object(coalesce(d.f#>>'{detail,data,original_language}','und'),
                                     d.f->>'original_title'),2)
    ) AS field(name,labels,priority)
    CROSS JOIN LATERAL jsonb_each_text(field.labels) t
    WHERE t.key <> 'und' AND t.key ~ '^[A-Za-z]{2,3}([_-][A-Za-z]{2,4}){0,2}$'
        AND btrim(t.value) <> ''
), chosen AS (
    SELECT DISTINCT ON (tag,name) tag,name,value,provider
    FROM offers
    ORDER BY tag,name,(language=$2) DESC,priority,
        CASE provider WHEN 'tmdb' THEN 0 WHEN 'musicbrainz' THEN 0 ELSE 1 END,
        provider,language,external,value
), variants AS (
    SELECT tag,jsonb_object_agg(name,jsonb_build_object('value',value,'source',provider)) AS fields
    FROM chosen GROUP BY tag
), base AS MATERIALIZED (
    SELECT coalesce(jsonb_object_agg(tag,fields),'{}'::jsonb) AS texts FROM variants
), labels AS (
    SELECT coalesce(jsonb_object_agg(t.key, coalesce(base.texts->t.key,'{}'::jsonb)
        || jsonb_build_object('title',jsonb_build_object('source','wikidata','value',t.value))),
        '{}'::jsonb) AS additions
    FROM base JOIN sources s ON s.provider='wikidata'
    CROSS JOIN LATERAL jsonb_each_text(s.f->'titles') t
    WHERE catalog_text(base.texts,t.key,'title') IS NULL
)
SELECT base.texts || labels.additions FROM base CROSS JOIN labels
