-- A search for a common word reads every match before it knows the kind, and
-- most matches are songs. One index for each kind that is searched by itself.
-- Build these with CONCURRENTLY first on a database in use.
CREATE INDEX IF NOT EXISTS idx_items_words_artist ON items USING gin (words(title))
    WHERE kind = 'artist';
CREATE INDEX IF NOT EXISTS idx_items_words_album ON items USING gin (words(title))
    WHERE kind = 'album';
CREATE INDEX IF NOT EXISTS idx_items_words_other ON items USING gin (words(title))
    WHERE kind IN ('movie','show','season','episode','person','company','collection','book','work',
        'label','series','event','place','area','instrument','genre');
