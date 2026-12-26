-- Which genres a tag, or a word of Last.fm, stands for. A name that a list
-- has as a whole is that genre. Else each half of "punk/new wave" counts.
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
