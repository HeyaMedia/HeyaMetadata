-- This optional mirror is installed only by the first successful snapshot.
CREATE SCHEMA mb_index;

CREATE TABLE mb_index.document (
    kind text NOT NULL,
    mbid uuid NOT NULL,
    sequence bigint NOT NULL,
    raw_bytes integer NOT NULL,
    body jsonb COMPRESSION lz4 NOT NULL,
    PRIMARY KEY (kind, mbid)
);

-- Look up a discography or its editions without indexing every nested field.
CREATE INDEX mb_artist_credit ON mb_index.document
    USING gin ((body->'artist-credit') jsonb_path_ops) WHERE kind='release-group';
CREATE INDEX mb_release_group ON mb_index.document
    ((body#>>'{release-group,id}')) WHERE kind='release';

CREATE TABLE mb_index.checkpoint (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    kinds text[] NOT NULL,
    snapshot bigint NOT NULL,
    sequence bigint NOT NULL CHECK (sequence >= snapshot),
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Every hourly 404 accepted after a publication delay stays visible until
-- a signed full inventory covers that hour or we receive the missing file.
CREATE TABLE mb_index.gap (
    sequence bigint NOT NULL,
    kind text NOT NULL,
    PRIMARY KEY (sequence,kind)
);
