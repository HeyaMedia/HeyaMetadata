-- A merged recording uses one more rate-limited provider turn. Persist
-- only the new MBID, never an upstream URL or a self-reference.
SET LOCAL lock_timeout = '5s';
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
        (provider='musicbrainz' AND kind='recording' AND continuation<>external AND
         continuation<>'00000000-0000-0000-0000-000000000000' AND
         continuation ~ '^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$')
    ) NOT VALID;
