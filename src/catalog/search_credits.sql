
-- Published screen credits already contain a verified target, a name and
-- often a portrait. Promote the saved profile as soon as one is published.
UNION ALL
SELECT target_id AS id, target_kind AS kind, NULL AS musicbrainz,
       argMax(credit_name,quality) AS title, '' AS language,'' AS date,'' AS sort_date,
       0 AS provider_count,uniqExact(parent) AS votes, min(score) AS relevance,
       argMax(credit_photo,quality) AS photo
FROM (
    SELECT p.entity_id AS parent,toUUIDOrNull(ref.entity_id) AS target_id,ref.target.kind AS target_kind,
           ref.title AS credit_name, if(ref.target.scheme='tmdb',ref.image,'') AS credit_photo,
           (credit_photo!='',p.language='en-US',p.language='und',credit_name,credit_photo) AS quality,
           lowerUTF8(credit_name) AS label,
           replaceRegexpAll(label,'[^\\p{L}\\p{N}]','') AS compact,
           multiIf({q:String}='' OR label={q:String} OR (notEmpty({key:String}) AND compact={key:String}),0,
                   startsWith(label,{q:String}),2,3) AS score
    FROM heya_catalog_docs p
    ARRAY JOIN JSONExtract(links,'Array(Tuple(entity_id String, title String, target Tuple(kind String,scheme String,value String), image String, relation String))') AS ref
    PREWHERE p.deleted=0 AND p.token IN (SELECT token FROM heya_visible FINAL)
      AND p.kind IN ('movie','tv','anime','episode','anime_episode','season','anime_season')
    WHERE isNotNull(target_id) AND credit_name!=''
      AND ((target_kind='person' AND (({group:String}='people' AND ref.relation IN ('cast','guest_stars','crew','creator'))
               OR ({group:String}='' AND ref.relation IN ('cast','guest_stars'))))
        OR (target_kind='collection' AND {group:String}='collections' AND ref.relation='collection'))
      AND target_id NOT IN (SELECT entity_id FROM heya_catalog)
      AND ({q:String}='' OR position(label,{q:String})>0
           OR (notEmpty({key:String}) AND position(compact,{key:String})>0)
           OR ref.entity_id={q:String} OR ref.target.value={q:String})
)
GROUP BY target_kind,target_id
