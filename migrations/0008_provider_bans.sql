-- A provider that bans or reports a spent daily limit is closed until
-- banned_until. The count grows with repeated bans and survives a restart.
-- requeue_after paces the lookups that were put off meanwhile.
SET LOCAL lock_timeout = '5s';
ALTER TABLE provider_gate
    ADD COLUMN bans integer NOT NULL DEFAULT 0 CHECK (bans >= 0),
    ADD COLUMN banned_until timestamptz,
    ADD COLUMN requeue_after timestamptz NOT NULL DEFAULT now();

-- AniDB must not be asked for the same anime twice within 24 hours. The row
-- is written before the request, and the answer is kept when it arrives.
CREATE TABLE anidb_answer (
    aid bigint PRIMARY KEY CHECK (aid > 0),
    requested_at timestamptz NOT NULL DEFAULT now(),
    body bytea
);

-- AniDB banned after about 240 requests in two hours at one per 6 seconds.
INSERT INTO provider_budget VALUES ('anidb','rolling_day',150) ON CONFLICT DO NOTHING;
UPDATE provider_gate SET interval_ms=10000 WHERE provider='anidb' AND interval_ms<10000;

CREATE INDEX later_sources ON source_record(provider,deadline) WHERE state='failed' AND error_code='later';

-- Lookups that never got their turn, and those refused by a ban, are asked again.
UPDATE source_record SET error_code='later'
WHERE provider IN ('anidb','omdb') AND state='failed' AND entity_id IS NOT NULL AND document IS NULL
  AND (error_code='expired' AND attempts=0 OR error_code='anidb_banned');

-- A merged MusicBrainz record uses one more turn at the provider gate.
ALTER TABLE source_record
    DROP CONSTRAINT valid_continuation,
    ADD CONSTRAINT valid_continuation CHECK (
        continuation IS NULL OR
        (provider='coverart' AND length(continuation)<=512) OR
        (provider='youtube' AND kind='track_video' AND
         continuation ~ '^[A-Za-z0-9_-]{11}(,[A-Za-z0-9_-]{11}){0,7}$') OR
        (provider='tvmaze' AND kind IN ('tv','anime') AND
         external ~ '^(tvdb:[1-9][0-9]{0,18}|imdb:tt[0-9]{7,12})$' AND
         continuation ~ '^[1-9][0-9]{0,18}$') OR
        (provider='musicbrainz' AND kind IN ('artist','release_group','release','recording') AND
         continuation<>external AND continuation<>'00000000-0000-0000-0000-000000000000' AND
         continuation ~ '^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$')
    ) NOT VALID;
