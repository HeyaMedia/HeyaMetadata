-- The songs and albums of an artist are read from the index alone.
DROP INDEX idx_songs_credit;
CREATE INDEX idx_songs_credit ON songs (artist_credit_id) INCLUDE (item_id);
DROP INDEX idx_albums_credit;
CREATE INDEX idx_albums_credit ON albums (artist_credit_id) INCLUDE (item_id);
