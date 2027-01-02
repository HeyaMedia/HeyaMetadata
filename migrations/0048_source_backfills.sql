-- Where the daily portion of a source goes on. It walks the artists a few at a
-- time, so that it costs the same however many there are.
CREATE TABLE source_backfills (
    provider text PRIMARY KEY REFERENCES providers,
    -- The last item it looked at. After the last of all it starts again.
    after_item integer NOT NULL DEFAULT 0,
    -- The portion of the day, and what it has done so far.
    began_at timestamptz,
    looked integer NOT NULL DEFAULT 0,
    queued integer NOT NULL DEFAULT 0
);
