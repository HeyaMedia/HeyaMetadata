-- Only the worker has provider credentials. Share capability names with the
-- readers without copying credentials or changing provider pacing and pauses.
ALTER TABLE provider_gate ADD COLUMN automatic boolean NOT NULL DEFAULT false;

-- Record which provider an automatic section will contact before admission.
-- Explicit client requests may still be waiting for an identifier.
-- A verified cour address is scoped to the series. Carry it with the job
-- so admission never has to read an archive under the queue lock.
ALTER TABLE lookup_extra ADD COLUMN provider text, ADD COLUMN cour text;

INSERT INTO api_client(id,name,token_hash)
VALUES ('ad16b746-32a0-4362-987a-f978bf4aeb59','heya-catalogue',''::bytea)
ON CONFLICT (id) DO NOTHING;
