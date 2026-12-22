ALTER TABLE heya_mb_item ADD COLUMN IF NOT EXISTS genre_notes Array(LowCardinality(String)) AFTER genre_counts;
