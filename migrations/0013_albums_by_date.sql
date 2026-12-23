-- The newest albums of an artist with hundreds of thousands of them, such as
-- "Various Artists", are found in the order of the dates.
CREATE INDEX IF NOT EXISTS idx_items_albums_by_date ON items (date DESC NULLS LAST, uuid)
    WHERE kind='album';
