-- The rows of 0001 replaced the JSON copy of MusicBrainz and its song index.
-- The tables are larger than the size that ClickHouse deletes by default.
DROP VIEW IF EXISTS heya_mb_song_view SYNC;
DROP TABLE IF EXISTS heya_mb_song SYNC SETTINGS max_table_size_to_drop=0;
DROP TABLE IF EXISTS heya_mb_song_build SYNC SETTINGS max_table_size_to_drop=0;
DROP TABLE IF EXISTS heya_mb_artist_rank SYNC;
DROP TABLE IF EXISTS heya_musicbrainz SYNC SETTINGS max_table_size_to_drop=0;
