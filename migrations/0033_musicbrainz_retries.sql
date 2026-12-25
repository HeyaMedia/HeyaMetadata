-- Types of an export that are applied, until the whole run has succeeded. A
-- second run of the same export skips them.
CREATE TABLE musicbrainz_export_types (
    kind text PRIMARY KEY,
    checksum text NOT NULL,
    sequence integer NOT NULL,
    applied_at timestamptz NOT NULL DEFAULT now()
);
-- When a packet without any of its files was last asked for again.
ALTER TABLE musicbrainz_updates ADD COLUMN asked_at timestamptz;
