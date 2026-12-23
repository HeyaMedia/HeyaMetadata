-- Provider work only: never IDs of clients, search text, fingerprints,
-- external identifiers or raw error messages. $1 names the record.
WITH recent AS (
    (SELECT id,item_id,provider,section,state,error,checked_at AS at FROM sources
     WHERE checked_at IS NOT NULL AND section NOT LIKE 'search%' AND section<>'artist_url'
     ORDER BY checked_at DESC LIMIT 30)
    UNION ALL
    (SELECT id,item_id,provider,section,'running',NULL,now() FROM sources
     WHERE state='running' LIMIT 30)
)
SELECT r.provider,r.section AS kind,
    CASE r.state WHEN 'failed' THEN 'discarded' WHEN 'running' THEN 'running'
        WHEN 'waiting' THEN 'retryable' ELSE 'completed' END AS state,
    i.uuid AS entity_id,i.title,to_jsonb(r.at)#>>'{}' AS at,NULL::bigint AS duration_ms,
    CASE WHEN r.error ~ '^[a-z_]{1,48}$' THEN r.error END AS error
FROM recent r LEFT JOIN items i ON i.id=r.item_id AND $1::boolean
ORDER BY r.at DESC,r.id DESC LIMIT 30
