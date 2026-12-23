-- A credit is found by its first artist, as named there. Popular artists have
-- thousands of credits with others.
CREATE INDEX IF NOT EXISTS idx_credit_names_first
    ON artist_credit_names (artist_id, name, coalesce(join_phrase, '')) WHERE position = 0;
