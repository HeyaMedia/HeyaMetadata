-- MusicBrainz as fields. One row per record of every type, including the
-- recordings that MusicBrainz only publishes inside its releases.
CREATE TABLE heya_mb_item
(
    batch UUID,
    kind LowCardinality(String),
    mbid UUID,
    sequence UInt64,
    raw_bytes UInt32,

    title String CODEC(ZSTD(3)),
    name_key String CODEC(ZSTD(3)),
    sort_name String CODEC(ZSTD(3)),
    description String CODEC(ZSTD(3)),
    disambiguation String CODEC(ZSTD(3)),
    annotation String CODEC(ZSTD(5)),
    search_text String CODEC(ZSTD(3)),
    date LowCardinality(String),
    type LowCardinality(String),
    type_id LowCardinality(String),
    country LowCardinality(String),

    credits Array(UUID),
    credit_names Array(String) CODEC(ZSTD(3)),
    credit_joins Array(LowCardinality(String)),
    credit_key String CODEC(ZSTD(3)),
    album_group Nullable(UUID),

    alias_names Array(String) CODEC(ZSTD(3)),
    alias_sorts Array(String) CODEC(ZSTD(3)),
    alias_locales Array(LowCardinality(String)),
    alias_types Array(LowCardinality(String)),
    alias_type_ids Array(LowCardinality(String)),
    alias_primary Array(Int8),
    alias_begins Array(LowCardinality(String)),
    alias_ends Array(LowCardinality(String)),
    alias_ended Array(Bool),

    genre_names Array(LowCardinality(String)),
    genre_ids Array(LowCardinality(String)),
    genre_counts Array(Int32),
    tag_names Array(LowCardinality(String)),
    tag_counts Array(Int32),
    rating Nullable(Float32),
    votes UInt32,

    begin LowCardinality(String),
    end LowCardinality(String),
    ended Bool,
    area Nullable(UUID),
    area_name LowCardinality(String),
    begin_area Nullable(UUID),
    begin_area_name LowCardinality(String),
    end_area Nullable(UUID),
    end_area_name LowCardinality(String),
    gender LowCardinality(String),
    gender_id LowCardinality(String),
    ipis Array(String),
    isnis Array(String),
    label_code Nullable(UInt32),
    iso1 Array(LowCardinality(String)),
    iso2 Array(LowCardinality(String)),
    iso3 Array(LowCardinality(String)),
    address String CODEC(ZSTD(3)),
    latitude Nullable(Float64),
    longitude Nullable(Float64),
    setlist String CODEC(ZSTD(5)),
    time LowCardinality(String),
    cancelled Bool,
    about String CODEC(ZSTD(5)),

    primary_type LowCardinality(String),
    primary_type_id LowCardinality(String),
    secondary_types Array(LowCardinality(String)),
    secondary_type_ids Array(LowCardinality(String)),

    barcode Nullable(String) CODEC(ZSTD(3)),
    asin String CODEC(ZSTD(3)),
    packaging LowCardinality(String),
    packaging_id LowCardinality(String),
    status LowCardinality(String),
    status_id LowCardinality(String),
    quality LowCardinality(String),
    language LowCardinality(String),
    script LowCardinality(String),
    event_dates Array(LowCardinality(String)),
    event_areas Array(UUID),
    event_area_names Array(LowCardinality(String)),
    label_ids Array(UUID),
    label_names Array(LowCardinality(String)),
    catalog_numbers Array(Nullable(String)),
    cover_count UInt32,
    cover_artwork Bool,
    cover_front Bool,
    cover_back Bool,
    cover_darkened Bool,
    medium_ids Array(UUID),
    medium_positions Array(UInt32),
    medium_titles Array(String),
    medium_formats Array(LowCardinality(String)),
    medium_format_ids Array(LowCardinality(String)),
    medium_counts Array(UInt32),
    medium_offsets Array(Nullable(UInt32)),
    disc_media Array(UInt32),
    disc_ids Array(String),
    disc_sectors Array(UInt32),
    disc_offsets Array(Array(UInt32)),

    length Nullable(UInt32),
    video Bool,
    isrcs Array(String),
    iswcs Array(String),
    languages Array(LowCardinality(String)),
    attribute_types Array(LowCardinality(String)),
    attribute_type_ids Array(LowCardinality(String)),
    attribute_values Array(String),
    attribute_value_ids Array(LowCardinality(String)),

    INDEX ft search_text TYPE text(tokenizer=ngrams(2)),
    INDEX by_name name_key TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX by_isrc isrcs TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX by_credit credits TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX by_group album_group TYPE bloom_filter(0.001) GRANULARITY 1
)
ENGINE=MergeTree
PARTITION BY kind
ORDER BY (kind,mbid,batch)
SETTINGS non_replicated_deduplication_window=10000;

-- One row per track of a release. The recording is its own item.
CREATE TABLE heya_mb_track
(
    batch UUID,
    sequence UInt64,
    release UUID,
    medium UInt32,
    part LowCardinality(String),
    position UInt32,
    id UUID,
    number LowCardinality(String),
    title String CODEC(ZSTD(3)),
    length Nullable(UInt32),
    recording UUID,
    credits Array(UUID),
    credit_names Array(String) CODEC(ZSTD(3)),
    credit_joins Array(LowCardinality(String)),

    INDEX by_recording recording TYPE bloom_filter(0.001) GRANULARITY 1
)
ENGINE=MergeTree
ORDER BY (release,batch,medium,part,position)
SETTINGS non_replicated_deduplication_window=10000;

-- One row per relationship: composer, conductor, performer, member, website.
-- MusicBrainz lists a relationship on both of its ends, and so does this.
CREATE TABLE heya_mb_link
(
    batch UUID,
    sequence UInt64,
    source_kind LowCardinality(String),
    source UUID,
    ord UInt32,
    type LowCardinality(String),
    type_id LowCardinality(String),
    direction LowCardinality(String),
    target_kind LowCardinality(String),
    target UUID,
    target_name String CODEC(ZSTD(3)),
    begin LowCardinality(String),
    end LowCardinality(String),
    ended Bool,
    attributes Array(LowCardinality(String)),
    attribute_ids Array(LowCardinality(String)),
    value_names Array(LowCardinality(String)),
    value_texts Array(String),
    credit_attributes Array(LowCardinality(String)),
    credit_texts Array(String),
    ordering_key Nullable(UInt32),
    source_credit String CODEC(ZSTD(3)),
    target_credit String CODEC(ZSTD(3))
)
ENGINE=MergeTree
PARTITION BY source_kind
ORDER BY (source_kind,source,batch,ord)
SETTINGS non_replicated_deduplication_window=10000;
