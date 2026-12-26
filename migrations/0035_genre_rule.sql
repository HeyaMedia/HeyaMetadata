-- A free tag, and any word of Last.fm, counts as a genre only when a list that
-- people look after has that genre. The rows with `listed` are styles that
-- MusicBrainz does not call genres, and Discogs does.
ALTER TABLE genres ADD COLUMN listed boolean NOT NULL DEFAULT false;
WITH styles(name) AS (
    VALUES ('abstract'), ('acid'), ('acoustic'), ('chamber music'), ('chanson'), ('choral'), ('fusion'),
           ('future jazz'), ('indie'), ('minimal'), ('novelty'), ('parody'), ('score'),
           ('soundtrack'), ('theme'), ('tribal'), ('video game music'), ('vocal'), ('vocaloid'), ('world music')
), known AS (
    UPDATE genres g SET listed = true FROM styles s
    WHERE g.type = 'genre' AND g.note IS NULL AND lower(g.name) = s.name RETURNING s.name
)
INSERT INTO genres (type, name, listed)
SELECT 'genre', s.name, true FROM styles s WHERE s.name NOT IN (SELECT name FROM known);
-- Tags that mean a genre of another name.
INSERT INTO genre_names (genre_id, type, name)
SELECT g.id, 'tag', s.name FROM (VALUES
    ('christmas music', 'christmas'), ('christmas music', 'xmas'),
    ('doom metal', 'doom'),
    ('electro', 'elektro'),
    ('gothic rock', 'goth rock'),
    ('hardcore hip hop', 'hardcore rap'),
    ('pop', 'contemporary pop'),
    ('r&b', 'r b'),
    ('rock', 'album rock'),
    ('soundtrack', 'film score'), ('soundtrack', 'film soundtrack'),
    ('soundtrack', 'movie score'), ('soundtrack', 'movie soundtrack'),
    ('soundtrack', 'original soundtrack'), ('soundtrack', 'ost'), ('soundtrack', 'tv soundtrack'),
    ('stoner rock', 'stoner'),
    ('synth-pop', 'synth'),
    ('synthwave', 'retrowave'),
    ('video game music', 'vgm'),
    ('world music', 'world')
) s(genre, name)
CROSS JOIN LATERAL (
    SELECT id FROM genres WHERE type = 'genre' AND lower(genres.name) = s.genre AND note IS NULL
    ORDER BY musicbrainz_id IS NULL, NOT listed, id LIMIT 1
) g ON CONFLICT DO NOTHING;

-- The genres that a tag or a word of Last.fm stands for. The hourly cleanup
-- settles it again with the same statement, for new tags.
CREATE TABLE word_genres (
    word_id integer NOT NULL REFERENCES genres ON DELETE CASCADE,
    genre_id integer NOT NULL REFERENCES genres ON DELETE CASCADE,
    PRIMARY KEY (word_id, genre_id)
);
CREATE INDEX idx_word_genres_genre ON word_genres (genre_id);
WITH named AS MATERIALIZED (
    SELECT id, type, lower(name) AS name, fold(replace(name, '&', 'and')) AS same FROM genres
    WHERE type IN ('genre', 'tag')
), wanted AS MATERIALIZED (
    -- The rows whose name is no proof: tags, and what only Last.fm says.
    SELECT n.id, n.name AS part, n.same, true AS whole FROM named n
    UNION ALL
    SELECT n.id, btrim(half), fold(replace(half, '&', 'and')), false
    FROM named n, regexp_split_to_table(n.name, '/') half WHERE n.name LIKE '%/%'
), known AS MATERIALIZED (
    SELECT DISTINCT ON (n.same) n.same, n.id FROM named n JOIN genres g ON g.id = n.id
    WHERE n.type = 'genre' AND n.same <> '' AND (g.listed OR g.musicbrainz_id IS NOT NULL OR EXISTS (
        SELECT FROM item_genres i WHERE i.genre_id = g.id AND i.provider <> 'lastfm'))
    ORDER BY n.same, g.musicbrainz_id IS NULL, NOT g.listed, n.id
), found AS MATERIALIZED (
    SELECT w.id, w.whole, coalesce(s.genre_id, k.id) AS genre_id FROM wanted w
    LEFT JOIN genre_names s ON s.type = 'tag' AND s.name = w.part
    LEFT JOIN known k ON k.same = w.same
    WHERE coalesce(s.genre_id, k.id) IS NOT NULL
), want AS MATERIALIZED (
    SELECT DISTINCT f.id AS word_id, f.genre_id FROM found f
    WHERE f.whole OR NOT EXISTS (SELECT FROM found x WHERE x.id = f.id AND x.whole)
), gone AS (
    DELETE FROM word_genres w WHERE NOT EXISTS (
        SELECT FROM want x WHERE x.word_id = w.word_id AND x.genre_id = w.genre_id)
)
INSERT INTO word_genres (word_id, genre_id) SELECT word_id, genre_id FROM want
ON CONFLICT DO NOTHING;
ANALYZE word_genres;

-- Texts are no longer shown in any language there is. Tell media servers about
-- the items that lose one: without an English text or one of no stated
-- language, or with one in another script that states no language.
CREATE TEMPORARY TABLE unread ON COMMIT DROP AS
    SELECT i.id, i.uuid FROM items i JOIN (
        SELECT d.item_id FROM descriptions d LEFT JOIN terms l ON l.id = d.language_id
        WHERE d.type IN ('overview', 'biography', 'note')
        GROUP BY d.item_id
        HAVING bool_and(l.code IS NOT NULL AND l.code !~ '^en')
            OR bool_or(l.code IS NULL AND d.text ~ '[\u0370-\u1fff\u3040-\u9fff\uac00-\ud7a3]{4}')
    ) t ON t.item_id = i.id;
UPDATE items SET changed_at = now() WHERE id IN (SELECT id FROM unread);
WITH numbered AS (
    UPDATE service SET last_change = last_change + (SELECT count(*) FROM unread)
    RETURNING last_change
)
INSERT INTO changes (id, item_uuid, action)
SELECT n.last_change - row_number() OVER (ORDER BY u.id) + 1, u.uuid, 'changed'
FROM unread u CROSS JOIN numbered n;
