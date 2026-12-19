-- A record can have several requests for one provider. Finish a provider
-- only when all its sections settle. Ignore dormant plans lacking an ID.
WITH tasks AS (
    SELECT provider, CASE
        WHEN state IN ('queued','running') AND deadline <= now() THEN 'failed'
        WHEN state='running' THEN 'fetching'
        WHEN state='queued' AND attempts>0 THEN 'retrying'
        WHEN state='queued' THEN 'waiting'
        ELSE state END AS state
    FROM source_record WHERE entity_id=$1 AND kind=(SELECT kind FROM entity WHERE id=$1)
    UNION ALL
    SELECT coalesce(s.provider, x.provider, CASE
        WHEN x.section IN ('discography','top_tracks','similar') THEN 'deezer'
        WHEN x.section='artwork' AND e.kind IN ('release','release_group') THEN 'coverart'
        WHEN x.section='artwork' THEN 'fanart'
        WHEN x.section='watch' THEN 'tmdb'
        WHEN x.section='ratings' THEN 'omdb'
        WHEN x.section='numbering' THEN 'thexem'
        WHEN x.section='lyrics' THEN 'lrclib'
        WHEN x.section LIKE 'release_groups%' THEN 'musicbrainz'
        WHEN x.section='apple_similar' THEN 'apple'
        WHEN x.section='lastfm_similar' THEN 'lastfm'
        ELSE x.section END),
        CASE WHEN s.state='running' THEN 'fetching'
             WHEN s.attempts>0 OR x.due>now() THEN 'retrying' ELSE 'waiting' END
    FROM lookup_extra x JOIN entity e ON x.entity_id=e.id LEFT JOIN source_record s ON s.generation=x.generation
    WHERE x.entity_id=$1 AND x.deadline>now() AND (x.generation IS NOT NULL OR x.due IS NOT NULL)
), providers AS (
    SELECT CASE WHEN provider='apple_music' THEN 'apple' ELSE provider END AS name,
        CASE WHEN bool_or(state='fetching') THEN 'fetching'
             WHEN bool_or(state='retrying') THEN 'retrying'
             WHEN bool_or(state='waiting') THEN 'waiting'
             WHEN bool_or(state='ready') AND bool_or(state='failed') THEN 'partial'
             WHEN bool_or(state='ready') THEN 'ready'
             WHEN bool_or(state='failed') THEN 'failed' ELSE 'missing' END AS state
    FROM tasks GROUP BY 1
)
SELECT (array_agg(p.revision ORDER BY (p.language=$2) DESC,
        (p.language='und') DESC, (p.language='en-US') DESC,p.language))[1],
    EXISTS(SELECT FROM catalog_delivery WHERE entity_id=$1),
    coalesce((SELECT jsonb_agg(jsonb_build_array(name,state) ORDER BY name) FROM providers),'[]'::jsonb)
FROM projection p JOIN entity e ON p.entity_id=e.id
WHERE e.id=$1 AND NOT e.retired HAVING count(*)>0
