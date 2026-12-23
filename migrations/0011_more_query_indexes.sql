-- Build these with CONCURRENTLY first on a database in use.

-- A genre by its name. The trigram index reads thousands of names for a short
-- one such as "rock".
CREATE INDEX IF NOT EXISTS idx_genres_name ON genres (lower(name));
