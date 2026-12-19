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
    body String CODEC(ZSTD(5)),
    title String CODEC(ZSTD(5)),
    description String CODEC(ZSTD(5)),
    search_text String CODEC(ZSTD(5)),
    INDEX ft search_text TYPE text(tokenizer=ngrams(2))
)
ENGINE=MergeTree
PARTITION BY kind
ORDER BY (kind,mbid,batch)
