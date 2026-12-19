-- Count retained source generations, not every River wake-up. A job that
-- commits a negative result or parks an error still completes in River.
WITH jobs AS (
    SELECT id, state, args, attempted_at, finalized_at FROM river_job
    WHERE kind='fetch_source' AND state IN ('completed','discarded')
        AND finalized_at >= now()-interval '1 hour'
    UNION ALL
    (SELECT id, state, args, attempted_at, finalized_at FROM river_job
     WHERE kind='fetch_source' AND state IN ('completed','discarded')
        AND finalized_at < now()-interval '1 hour' ORDER BY id DESC LIMIT 120)
    UNION ALL
    SELECT id, state, args, attempted_at, finalized_at FROM river_job
    WHERE kind='fetch_source' AND state IN ('running','retryable')
), latest AS (
    SELECT DISTINCT ON (s.generation) s.provider,s.kind,s.language,
        CASE WHEN $1::boolean THEN s.entity_id END AS entity_id,
        CASE WHEN j.state='discarded' THEN 'discarded'
            WHEN s.state IN ('missing','ready') THEN 'completed'
            WHEN s.state='queued' THEN 'retryable' ELSE s.state END AS state,
        CASE WHEN s.error_code ~ '^[a-z_]{1,48}$' THEN s.error_code END AS error,
        coalesce(j.finalized_at,j.attempted_at) AS at,
        floor(extract(epoch FROM j.finalized_at-j.attempted_at)*1000)::bigint AS duration_ms, j.id
    FROM jobs j JOIN source_record s ON s.generation=(j.args->>'generation')::uuid
    WHERE j.attempted_at IS NOT NULL AND NOT starts_with(s.kind,'search_')
      AND s.kind<>'artist_url'
      AND (j.state='discarded' OR s.attempts>(j.args->>'previous_attempts')::int)
    ORDER BY s.generation, coalesce(j.finalized_at,j.attempted_at) DESC,j.id DESC
), recent AS (
    SELECT * FROM latest ORDER BY at DESC,id DESC LIMIT 30
), visible AS (
    SELECT r.*,p.title FROM recent r LEFT JOIN LATERAL (
        SELECT body->>'title' AS title FROM projection WHERE entity_id=r.entity_id
        ORDER BY (language=r.language) DESC,(language='und') DESC,(language='en-US') DESC,language LIMIT 1
    ) p ON true
)
SELECT jsonb_build_object(
    'jobs',coalesce((SELECT jsonb_agg(to_jsonb(v)-'language'-'id' ORDER BY at DESC,id DESC)
                    FROM visible v),'[]'::jsonb),
    'throughput',jsonb_build_object(
        'completed_5m',count(*) FILTER(WHERE state='completed' AND at>=now()-interval '5 minutes'),
        'failed_5m',count(*) FILTER(WHERE state IN ('failed','discarded') AND at>=now()-interval '5 minutes'),
        'completed_1h',count(*) FILTER(WHERE state='completed' AND at>=now()-interval '1 hour')
    )
) FROM latest
