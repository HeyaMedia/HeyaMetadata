-- Search finds people and collections by the names in published screen
-- credits. Reading them out of every document's links took over six seconds,
-- so keep just those names in a narrow table of their own.
CREATE TABLE heya_catalog_credit (
    token UUID, parent UUID, language LowCardinality(String),
    target_id UUID, target_kind LowCardinality(String), target_value String,
    relation LowCardinality(String), name String, label String, compact String, photo String
) ENGINE=MergeTree ORDER BY (target_kind,target_id,token);

CREATE MATERIALIZED VIEW IF NOT EXISTS heya_catalog_credit_feed TO heya_catalog_credit AS
SELECT token, entity_id AS parent, language,
    assumeNotNull(toUUIDOrNull(ref.entity_id)) AS target_id, ref.target.kind AS target_kind,
    ref.target.value AS target_value, ref.relation AS relation, ref.title AS name,
    lowerUTF8(ref.title) AS label, replaceRegexpAll(lowerUTF8(ref.title),'[^\\p{L}\\p{N}]','') AS compact,
    if(ref.target.scheme='tmdb',ref.image,'') AS photo
FROM heya_catalog_docs
ARRAY JOIN JSONExtract(links,'Array(Tuple(entity_id String, title String, target Tuple(kind String,scheme String,value String), image String, relation String))') AS ref
WHERE deleted=0 AND kind IN ('movie','tv','anime','episode','anime_episode','season','anime_season')
    AND toUUIDOrNull(ref.entity_id) IS NOT NULL AND ref.title!=''
    AND ((ref.target.kind='person' AND ref.relation IN ('cast','guest_stars','crew','creator'))
        OR (ref.target.kind='collection' AND ref.relation='collection'));

-- Documents published before the view existed. A repeated row does no harm,
-- because search counts distinct parents.
INSERT INTO heya_catalog_credit
SELECT token, entity_id, language,
    assumeNotNull(toUUIDOrNull(ref.entity_id)), ref.target.kind,
    ref.target.value, ref.relation, ref.title,
    lowerUTF8(ref.title), replaceRegexpAll(lowerUTF8(ref.title),'[^\\p{L}\\p{N}]',''),
    if(ref.target.scheme='tmdb',ref.image,'')
FROM heya_catalog_docs
ARRAY JOIN JSONExtract(links,'Array(Tuple(entity_id String, title String, target Tuple(kind String,scheme String,value String), image String, relation String))') AS ref
WHERE deleted=0 AND kind IN ('movie','tv','anime','episode','anime_episode','season','anime_season')
    AND toUUIDOrNull(ref.entity_id) IS NOT NULL AND ref.title!=''
    AND ((ref.target.kind='person' AND ref.relation IN ('cast','guest_stars','crew','creator'))
        OR (ref.target.kind='collection' AND ref.relation='collection'))
    AND token IN (SELECT token FROM heya_visible FINAL)
SETTINGS max_threads=2;
