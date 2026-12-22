-- Light results of provider searches. Each one has a catalog identity through
-- its claim. A detail read or a selection fetches the full record, and the
-- saved record then replaces this row in searches.
CREATE TABLE found (
    kind text NOT NULL,
    scheme text NOT NULL,
    value text NOT NULL,
    title text NOT NULL,
    artist text,
    date text,
    duration_ms bigint,
    -- The title without case and punctuation, for exact matches.
    name text NOT NULL,
    words tsvector GENERATED ALWAYS AS
        (to_tsvector('simple', title || ' ' || coalesce(artist, ''))) STORED,
    seen timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (kind, scheme, value)
);
CREATE INDEX found_name ON found (name, kind);
CREATE INDEX found_words ON found USING gin (words);
