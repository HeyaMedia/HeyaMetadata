-- Each row belongs to one source answer. Withdrawing the answer also
-- withdraws the evidence. Multiple uploads can describe one work.
CREATE TABLE source_music_videos (
    source_id integer NOT NULL REFERENCES source_records ON DELETE CASCADE,
    external_id text NOT NULL,
    title text NOT NULL,
    youtube text NOT NULL DEFAULT '' CHECK (youtube = '' OR youtube ~ '^[A-Za-z0-9_-]{11}$'),
    director text,
    year integer,
    channel text,
    url text,
    candidate boolean NOT NULL,
    featured boolean NOT NULL,
    version text,
    PRIMARY KEY (source_id, external_id, youtube)
);

-- Only explicit artist searches use this rule. The playback worker owns
-- its existing queue, lifetime and quota. Both jobs use the same provider.
INSERT INTO source_rules(provider, public, keep_days) VALUES ('youtube', true, 25)
ON CONFLICT DO NOTHING;
