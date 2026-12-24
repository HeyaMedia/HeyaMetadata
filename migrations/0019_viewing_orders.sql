-- The orders in which the titles of a collection can be watched: release,
-- story or another one. The first by position is the default.
CREATE TABLE viewing_orders (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    collection_id integer NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    name text NOT NULL,
    description text,
    provider text NOT NULL,
    UNIQUE (collection_id, name)
);

-- A movie, a show, a season or some episodes of a season. An open last episode
-- means the rest of the season.
CREATE TABLE viewing_order_items (
    order_id integer NOT NULL REFERENCES viewing_orders (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    item_id integer NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    first_episode integer CHECK (first_episode > 0),
    last_episode integer CHECK (last_episode >= first_episode),
    PRIMARY KEY (order_id, position)
);
CREATE INDEX idx_viewing_order_items_item ON viewing_order_items (item_id);
