CREATE TABLE IF NOT EXISTS heya_catalog_docs (
    token UUID,
    entity_id UUID, kind LowCardinality(String), language LowCardinality(String),
    revision UInt64, version UInt64, deleted UInt8,
    title String CODEC(ZSTD(5)), date String, latest_release String,
    body String CODEC(ZSTD(5)), links String CODEC(ZSTD(5)),
    localized String CODEC(ZSTD(5)), names Array(String) CODEC(ZSTD(5)),
    providers Array(String), genres Array(String), mbid Nullable(UUID),
    search_text String CODEC(ZSTD(5)),
    INDEX ft search_text TYPE text(tokenizer=ngrams(2)),
    votes UInt64 MATERIALIZED arrayMax(arrayMap(r -> JSONExtractUInt(r,'votes'), JSONExtractArrayRaw(body,'ratings'))),
    has_cover UInt8 MATERIALIZED arrayExists(a -> JSONExtractString(a,'category') IN
        ('poster','movieposter','tvposter','cover','front','artistthumb','profile'), JSONExtractArrayRaw(body,'artwork')),
    companies Array(Tuple(String,String,String)) MATERIALIZED arrayMap(l ->
        (JSONExtractString(l,'target','kind'),JSONExtractString(l,'target','value'),JSONExtractString(l,'title')),
        arrayFilter(l -> JSONExtractString(l,'target','scheme')='tmdb'
          AND ((JSONExtractString(l,'relation')='studio' AND JSONExtractString(l,'target','kind')='company')
            OR (JSONExtractString(l,'relation')='network' AND JSONExtractString(l,'target','kind')='network'))
          AND match(JSONExtractString(l,'target','value'),'^[0-9]{1,12}$'),JSONExtractArrayRaw(links))),
    company_text String MATERIALIZED lowerUTF8(arrayStringConcat(arrayMap(c -> c.3,companies),'\n')),
    INDEX ft_company company_text TYPE text(tokenizer=ngrams(2))
) ENGINE=MergeTree ORDER BY (entity_id,language,token)
