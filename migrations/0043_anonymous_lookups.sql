-- Allow lookups without a tracked server identity during the transition off
-- the clients table.
SET LOCAL lock_timeout = '15s';
ALTER TABLE lookups ALTER COLUMN client_id DROP NOT NULL;

CREATE INDEX IF NOT EXISTS idx_lookups_pending_checksum
    ON lookups (checksum)
    WHERE state = 'pending' AND client_id IS NULL;
