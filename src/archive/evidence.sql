CREATE TABLE IF NOT EXISTS heya_evidence
(
    id UUID,
    entity_id UUID,
    provider LowCardinality(String),
    kind LowCardinality(String),
    external String,
    language LowCardinality(String),
    revision UInt64,
    observed Int64,
    body String CODEC(ZSTD(5)),
    -- Extract only the columns needed to explore the graph. The original
    -- link documents remain available without storing a second JSON copy.
    edges Array(Tuple(relation String, scheme String, target_kind String, target String))
        MATERIALIZED arrayMap(x -> tuple(JSONExtractString(x,'relation'),
            JSONExtractString(x,'target','scheme'),JSONExtractString(x,'target','kind'),
            JSONExtractString(x,'target','value')), JSONExtractArrayRaw(body,'links'))
)
ENGINE=ReplacingMergeTree
ORDER BY id
