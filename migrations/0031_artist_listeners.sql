-- How many people listen to an artist, as ListenBrainz counts them, for the
-- artists whose name others bear too. Nulls: asked, and not known there.
CREATE TABLE artist_listeners (
    artist_id integer PRIMARY KEY REFERENCES items ON DELETE CASCADE,
    listeners bigint,
    listens bigint,
    checked_at timestamptz NOT NULL DEFAULT now()
);
