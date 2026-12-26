-- Finished answers that a proxy such as Cloudflare may hold for long, and what
-- has to be flushed there. All of it is empty while no flush is configured.

CREATE TABLE edge_answers (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    address text NOT NULL UNIQUE,
    by_tag boolean NOT NULL, -- an answer in several languages is flushed by its tag
    given_at timestamptz NOT NULL DEFAULT now(),
    flush_at timestamptz, -- it waits to be flushed since then
    item_uuids uuid[] NOT NULL -- every ID in the answer, also of what is no item
);
CREATE INDEX ON edge_answers USING gin (item_uuids);
CREATE INDEX ON edge_answers (flush_at) WHERE flush_at IS NOT NULL;

-- Changed items whose answers are looked for twice: at once, and again when no
-- answer from before the change can still be on its way.
CREATE TABLE edge_changes (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    item_uuid uuid NOT NULL, -- no foreign key: the item can be gone
    passed_at timestamptz
);
CREATE INDEX ON edge_changes (passed_at);

CREATE TABLE edge_state (
    single boolean PRIMARY KEY DEFAULT true CHECK (single),
    last_change bigint NOT NULL, -- of `changes`
    version text NOT NULL,
    all_at timestamptz, -- everything waits to be flushed since then
    worked_at timestamptz,
    flushed_at timestamptz
);
