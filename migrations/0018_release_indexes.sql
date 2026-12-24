-- The releases of an album or an artist, without opening each release.
CREATE INDEX IF NOT EXISTS idx_releases_of_album ON releases (album_id)
    INCLUDE (item_id) WHERE album_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_releases_of_credit ON releases (artist_credit_id) INCLUDE (item_id);
DROP INDEX idx_releases_album;
DROP INDEX idx_releases_credit;
