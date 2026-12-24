-- Last.fm is no longer queued by a read of a record: the line was far longer
-- than its monthly budget. What was asked for by name stays.
DELETE FROM sources s
WHERE s.provider = 'lastfm' AND s.state = 'waiting' AND s.attempts = 0
  AND NOT EXISTS (SELECT FROM lookup_sections l WHERE l.source_id = s.id);
