-- The genres of an item from one provider are one range of this index. With the
-- genre before the provider, PostgreSQL searched the index once per genre.
CREATE UNIQUE INDEX IF NOT EXISTS idx_item_genres_provider
    ON item_genres (item_id, provider, genre_id);
ALTER TABLE item_genres DROP CONSTRAINT item_genres_pkey;
ALTER TABLE item_genres ADD CONSTRAINT item_genres_pkey
    PRIMARY KEY USING INDEX idx_item_genres_provider;
