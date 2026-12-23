-- Covers are picked from the few items of a genre that have a picture.
CREATE INDEX IF NOT EXISTS idx_items_pictured ON items (id) WHERE image_id IS NOT NULL;
