-- Titles whose casts were saved since the people of one name were last joined.
-- The hourly run reads only these: the proof of a join is in a title's casts.
CREATE TABLE people_join_due (
    title_id integer PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE
);

-- When every TVmaze person was last looked at, for what no saved cast showed.
CREATE TABLE people_join_read (
    one boolean PRIMARY KEY DEFAULT true CHECK (one),
    read_at timestamptz NOT NULL
);
