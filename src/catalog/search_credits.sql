
-- Published screen credits already contain a verified target, a name and
-- often a portrait. Promote the saved profile as soon as one is published.
UNION ALL
SELECT target_id AS id, target_kind AS kind, NULL AS musicbrainz,
       argMax(credit_name,quality) AS title, '' AS language,'' AS date,'' AS sort_date,
       0 AS provider_count,uniqExact(parent) AS votes, min(score) AS relevance,
       argMax(credit_photo,quality) AS photo
FROM (
    SELECT parent, target_id, target_kind, name AS credit_name, photo AS credit_photo,
           (photo!='',language='en-US',language='und',name,photo) AS quality,
           multiIf({q:String}='' OR label={q:String} OR (notEmpty({key:String}) AND compact={key:String}),0,
                   startsWith(label,{q:String}),2,3) AS score
    FROM heya_catalog_credit
    PREWHERE {q:String}='' OR position(label,{q:String})>0
        OR (notEmpty({key:String}) AND position(compact,{key:String})>0)
        OR toString(target_id)={q:String} OR target_value={q:String}
    WHERE token IN (SELECT token FROM heya_visible FINAL)
      AND ((target_kind='person' AND (({group:String}='people' AND relation IN ('cast','guest_stars','crew','creator'))
               OR ({group:String}='' AND relation IN ('cast','guest_stars'))))
        OR (target_kind='collection' AND {group:String}='collections' AND relation='collection'))
      AND target_id NOT IN (SELECT entity_id FROM heya_catalog)
)
GROUP BY target_kind,target_id
