-- The names of TMDB, TVDB and TVmaze that mean the same. TMDB's combined
-- television genres, such as Sci-Fi & Fantasy, stay their own.
CREATE TEMP TABLE spelled ON COMMIT DROP AS SELECT * FROM (VALUES
    ('Science Fiction','Sci-Fi'), ('Science Fiction','Science-Fiction'),
    ('Children','Kids'),
    ('Sport','Sports'),
    ('Talk Show','Talk'), ('Talk Show','Talk-Show'),
    ('Game Show','Game-Show'),
    ('Reality','Reality-TV'),
    ('Soap','Soap Opera'),
    ('Mini-Series','Miniseries'),
    ('Home and Garden','Home & Garden')
) v(genre, name);

INSERT INTO genres (type, name) SELECT DISTINCT 'genre', genre FROM spelled ON CONFLICT DO NOTHING;

INSERT INTO genre_names (genre_id, type, name)
SELECT g.id, 'genre', s.name FROM spelled s
JOIN genres g ON g.type = 'genre' AND g.name = s.genre AND g.note IS NULL
ON CONFLICT DO NOTHING;

-- Move what was saved under another spelling, then drop that spelling.
INSERT INTO item_genres (item_id, genre_id, votes, position, provider)
SELECT ig.item_id, n.genre_id, ig.votes, ig.position, ig.provider
FROM genre_names n
JOIN genres old ON old.type = n.type AND old.name = n.name AND old.note IS NULL
    AND old.musicbrainz_id IS NULL AND old.id <> n.genre_id
JOIN item_genres ig ON ig.genre_id = old.id
ON CONFLICT DO NOTHING;

DELETE FROM genres old USING genre_names n
WHERE old.type = n.type AND old.name = n.name AND old.note IS NULL
    AND old.musicbrainz_id IS NULL AND old.id <> n.genre_id;
