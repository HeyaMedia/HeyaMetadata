-- What Wikidata says of a film, a series or a person beyond our own tables:
-- prizes, the book behind it, places and franchises. It is CC0.
--
-- Everything is by Wikidata's numbers: 25188 for Q25188. An item is found
-- through `external_ids`, so these tables lock none of the busy ones, and an
-- item that is joined with another keeps its facts.

-- Entities that a fact names, and those that have facts.
CREATE TABLE wiki_entities (
    id bigint PRIMARY KEY,
    asked_at timestamptz, -- empty: Wikidata is to be asked
    tmdb_person integer, -- a person's number at TMDB
    whole boolean NOT NULL DEFAULT false, -- its statements are wanted too, not only its name
    name text, -- in English, or else in another language. Empty: it has none
    groups bigint[] NOT NULL DEFAULT '{}' -- what it is, and what it is a part of
);
CREATE INDEX ON wiki_entities (asked_at NULLS FIRST);
CREATE INDEX ON wiki_entities (tmdb_person) WHERE tmdb_person IS NOT NULL;

CREATE TABLE wiki_facts (
    subject bigint NOT NULL,
    object bigint NOT NULL,
    work bigint, -- the title that a person had a prize for
    type text NOT NULL CHECK (type IN ('won','nominated','based_on','filmed_in','set_in','period','part_of','author')),
    position smallint NOT NULL,
    year smallint,
    number text, -- in the order of `part_of`
    people bigint[] NOT NULL DEFAULT '{}', -- who had the prize for this title
    PRIMARY KEY (subject, type, position)
);
CREATE INDEX ON wiki_facts (object, type);

-- The kept answers that were read, with the reader's version.
CREATE TABLE wiki_reads (
    source_id integer PRIMARY KEY REFERENCES sources ON DELETE CASCADE,
    version smallint NOT NULL,
    read_at timestamptz NOT NULL DEFAULT now()
);
