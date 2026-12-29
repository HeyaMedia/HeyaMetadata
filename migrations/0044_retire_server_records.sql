-- Install only after the media server and HeyArr both poll receipt IDs.
-- Preserve pending work and the anonymous evidence that keeps items apart.
SET LOCAL lock_timeout = '15s';
ALTER TABLE match_decisions DROP COLUMN client_id;
ALTER TABLE lookups DROP COLUMN client_id, DROP COLUMN result;
DROP TABLE clients;
CREATE INDEX idx_lookup_queue ON lookups (created_at) WHERE state = 'pending';
CREATE INDEX idx_waiting_question ON lookups (checksum) WHERE state = 'pending';
