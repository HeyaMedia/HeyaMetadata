-- Daily counters keep the status page independent of the size of the queue.
-- A start is one turn granted by the shared gate, including additional calls.
-- A lookup can take several turns and has at most one final outcome.
CREATE TABLE provider_activity (
    provider text NOT NULL,
    day date NOT NULL DEFAULT ((now() AT TIME ZONE 'UTC')::date),
    starts bigint NOT NULL DEFAULT 0,
    matches bigint NOT NULL DEFAULT 0,
    misses bigint NOT NULL DEFAULT 0,
    failures bigint NOT NULL DEFAULT 0,
    last_success timestamptz,
    PRIMARY KEY (provider, day)
);

-- A saved answer proves a past success. It cannot tell us how many attempts
-- preceded it, so do not manufacture historical request counts.
INSERT INTO provider_activity(provider,last_success)
SELECT provider,max(checked_at) FROM sources
WHERE state='ready' AND checked_at IS NOT NULL GROUP BY provider;

-- LRCLIB v2 supplies availability and timing flags without the lyrics text.
-- Preserve the older lyrics index separately. A new answer takes precedence.
CREATE TABLE source_lyric_formats (
    source_id integer PRIMARY KEY REFERENCES source_records ON DELETE CASCADE,
    instrumental boolean NOT NULL,
    plain boolean NOT NULL,
    synced boolean NOT NULL,
    word_sync boolean NOT NULL
);
