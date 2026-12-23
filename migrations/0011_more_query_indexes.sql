-- Build these with CONCURRENTLY first on a database in use.

-- A genre by its name. The trigram index reads thousands of names for a short
-- one such as "rock".
CREATE INDEX IF NOT EXISTS idx_genres_name ON genres (lower(name));

-- The releases of an artist that belong to no release group. Without it every
-- release that credits the artist is read to find the few.
CREATE INDEX IF NOT EXISTS idx_releases_loose ON releases (artist_credit_id) INCLUDE (item_id)
    WHERE album_id IS NULL;

-- A word search over works, without reading the kind's part of idx_items_fold.
CREATE INDEX IF NOT EXISTS idx_items_words_work ON items USING gin (words(title))
    WHERE kind = 'work';
