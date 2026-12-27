-- Lists of titles that providers rank: trending, popular and upcoming ones, and
-- those of a genre, a studio or a network. The path is also the address.
CREATE TABLE charts (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    path text NOT NULL UNIQUE,
    kind item_kind NOT NULL,
    -- The order in which the lists are named.
    position integer NOT NULL,
    -- Of the genre, studio or network.
    name text,
    logo text,
    -- When the titles were read last, and when that was tried last.
    fetched_at timestamptz,
    tried_at timestamptz
);

-- What the list itself says of a title. Most titles have no item here, so they
-- are named by the ID that `provider` gives them.
CREATE TABLE chart_items (
    chart_id integer NOT NULL REFERENCES charts ON DELETE CASCADE,
    position integer NOT NULL,
    provider text NOT NULL,
    key text NOT NULL,
    title text NOT NULL,
    artist text,
    date text,
    overview text,
    poster text,
    backdrop text,
    rating real,
    votes integer,
    genres text[] NOT NULL DEFAULT '{}',
    PRIMARY KEY (chart_id, position)
);
