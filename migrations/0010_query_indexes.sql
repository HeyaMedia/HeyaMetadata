-- Build these with CONCURRENTLY first on a database in use.

-- People and the small screen kinds, searched by words. The wider index of
-- every other kind makes the planner read all items of the kind too.
CREATE INDEX IF NOT EXISTS idx_items_words_person ON items USING gin (words(title))
    WHERE kind = 'person';
CREATE INDEX IF NOT EXISTS idx_items_words_screen ON items USING gin (words(title))
    WHERE kind IN ('movie','show','collection','book');

-- A genre by its name. The trigram index reads thousands of names for a short
-- one such as "rock".
CREATE INDEX IF NOT EXISTS idx_genres_name ON genres (lower(name));
