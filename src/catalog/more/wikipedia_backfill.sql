WITH due AS (
    INSERT INTO sources AS s (provider,section,key,state,checked_at)
    SELECT 'wikipedia','artist_backfill','daily','ready',now()
    WHERE EXISTS (
        SELECT FROM source_rules r JOIN providers p USING (provider)
        WHERE r.provider='wikipedia' AND r.public AND r.closed_at IS NULL
          AND NOT p.paused AND (p.blocked_until IS NULL OR p.blocked_until<=now())
    )
    ON CONFLICT (provider,section,key,language_id) DO UPDATE SET checked_at=now()
    WHERE s.checked_at<=now()-interval '24 hours'
    RETURNING id
)
INSERT INTO sources (provider,section,key,state,retry_at)
SELECT 'wikipedia','artist',chosen.uuid::text,'waiting',now()
FROM due CROSS JOIN LATERAL (
    SELECT i.uuid
    FROM items i JOIN musicbrainz_records m ON m.item_id=i.id
    WHERE due.id IS NOT NULL AND i.kind='artist'
      AND NOT EXISTS (SELECT FROM descriptions d WHERE d.item_id=i.id AND d.type='biography')
      AND NOT EXISTS (SELECT FROM sources s
          WHERE s.provider='wikipedia' AND s.section='artist' AND s.key=i.uuid::text)
      AND (EXISTS (SELECT FROM external_ids e WHERE e.item_id=i.id AND e.provider='wikidata'
                    AND e.value ~ '^Q[0-9]+$')
           OR EXISTS (SELECT FROM websites w WHERE w.item_id=i.id AND NOT w.ended
                      AND w.url ~ '^https?://([a-z]+\.)?wikidata\.org/wiki/Q[0-9]+$'))
    LIMIT $1
) chosen
ON CONFLICT DO NOTHING
