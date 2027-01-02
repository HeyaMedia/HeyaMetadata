-- One step: $3 artists from where the last one ended. A portion of a day queues
-- at most $1 and looks at $2. No row: nothing to do now.
WITH turn AS MATERIALIZED (
    SELECT b.after_item,d.fresh,
        CASE WHEN d.fresh THEN 0 ELSE b.looked END AS looked,
        CASE WHEN d.fresh THEN 0 ELSE b.queued END AS queued
    FROM source_backfills b
    CROSS JOIN LATERAL (SELECT coalesce(b.began_at<=now()-interval '24 hours',true) AS fresh) d
    WHERE b.provider='wikipedia' AND (d.fresh OR b.queued<$1 AND b.looked<$2)
      AND EXISTS (
        SELECT FROM source_rules r JOIN providers p USING (provider)
        WHERE r.provider='wikipedia' AND r.public AND r.closed_at IS NULL
          AND NOT p.paused AND (p.blocked_until IS NULL OR p.blocked_until<=now()))
    FOR UPDATE OF b SKIP LOCKED
), page AS MATERIALIZED (
    SELECT a.item_id FROM turn t CROSS JOIN LATERAL (
        SELECT item_id FROM artists WHERE item_id>t.after_item ORDER BY item_id LIMIT $3) a
), chosen AS MATERIALIZED (
    SELECT i.id,i.uuid
    FROM page JOIN items i ON i.id=page.item_id JOIN musicbrainz_records m ON m.item_id=i.id
    WHERE NOT EXISTS (SELECT FROM descriptions d WHERE d.item_id=i.id AND d.type='biography')
      AND NOT EXISTS (SELECT FROM sources s
          WHERE s.provider='wikipedia' AND s.section='artist' AND s.key=i.uuid::text)
      -- As one question for each artist. Two with OR between them read the whole tables.
      AND EXISTS (
          SELECT FROM external_ids e WHERE e.item_id=i.id AND e.provider='wikidata'
              AND e.value ~ '^Q[0-9]+$'
          UNION ALL
          SELECT FROM websites w WHERE w.item_id=i.id AND NOT w.ended
              AND w.url ~ '^https?://([a-z]+\.)?wikidata\.org/wiki/Q[0-9]+$')
    ORDER BY i.id LIMIT (SELECT $1-queued FROM turn)
), added AS (
    INSERT INTO sources (provider,section,key,state,retry_at)
    SELECT 'wikipedia','artist',uuid::text,'waiting',now() FROM chosen ORDER BY uuid
    ON CONFLICT DO NOTHING
), seen AS (
    SELECT (SELECT count(*) FROM page) AS looked,(SELECT max(item_id) FROM page) AS last,
        (SELECT count(*) FROM chosen) AS queued,(SELECT max(id) FROM chosen) AS last_queued
)
UPDATE source_backfills b SET
    began_at=CASE WHEN t.fresh THEN now() ELSE b.began_at END,
    queued=t.queued+s.queued,
    -- All of them seen: that is enough for a day.
    looked=CASE WHEN s.looked<$3 THEN greatest($2,t.looked+s.looked) ELSE t.looked+s.looked END,
    after_item=CASE WHEN t.queued+s.queued>=$1 THEN s.last_queued
        WHEN s.looked<$3 THEN 0 ELSE s.last END
FROM turn t,seen s WHERE b.provider='wikipedia'
RETURNING s.queued
