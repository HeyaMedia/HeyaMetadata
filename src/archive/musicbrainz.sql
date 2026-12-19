CREATE TABLE IF NOT EXISTS heya_musicbrainz
(
    batch UUID,
    kind LowCardinality(String),
    mbid UUID,
    sequence UInt64,
    raw_bytes UInt32,
    credits Array(UUID),
    album_group Nullable(UUID),
    summary String CODEC(ZSTD(5)),
    date String,
    body String CODEC(ZSTD(5))
)
ENGINE=MergeTree
ORDER BY (kind,mbid,batch)
