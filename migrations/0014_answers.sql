-- The rest of what ClickHouse kept, apart from the catalogue, the evidence and
-- the MusicBrainz mirror. Saved answers go to `provider_answer` from 0011.

-- The movie response of one published observation, as gzip bytes.
CREATE TABLE movie_answer (
    id uuid PRIMARY KEY,
    checksum bytea NOT NULL CHECK (octet_length(checksum)=32),
    body bytea STORAGE EXTERNAL NOT NULL
);

-- What the AniDB titles were built from, so an equal dump writes nothing.
ALTER TABLE anidb_title_sync ADD COLUMN checksum bytea CHECK (octet_length(checksum)=32);
CREATE INDEX anidb_title_trigram ON anidb_title USING gin (normalized gin_trgm_ops);

-- How far `archive copy-postgres` has read the old answers.
CREATE TABLE answer_copy (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    provider text NOT NULL,
    entity_id uuid NOT NULL,
    kind text NOT NULL,
    external text NOT NULL,
    language text NOT NULL
);
