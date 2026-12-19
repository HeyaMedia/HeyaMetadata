, unique_members AS (
    SELECT DISTINCT ON (id) id,domain,kind,body FROM members WHERE NOT id=ANY($7::uuid[]) ORDER BY id,owner
), entities AS (
    SELECT domain,kind,count(*) AS total,
        count(*) FILTER (WHERE body#>>'{detail,kind}'=kind) AS with_detail
    FROM unique_members GROUP BY domain,kind
), refs AS (
    SELECT m.domain,r.relation,r.kind,r.scheme,r.parent_scheme,
        count(*) AS total,
        count(*) FILTER (WHERE m.body#>>'{detail,kind}'=m.kind) AS with_detail
    FROM screen_refs r JOIN members m USING(owner,id)
    GROUP BY m.domain,r.relation,r.kind,r.scheme,r.parent_scheme
), source_totals AS (
    SELECT m.domain,s.provider,count(DISTINCT m.id) FILTER (WHERE s.document IS NOT NULL) AS saved_entities,
        count(*) FILTER (WHERE s.document IS NOT NULL) AS saved_sources,
        count(*) FILTER (WHERE s.state IN ('queued','running')) AS pending,
        count(*) FILTER (WHERE s.state='missing') AS missing,
        count(*) FILTER (WHERE s.state='failed') AS failed
    FROM unique_members m JOIN source_record s ON s.entity_id=m.id
    GROUP BY m.domain,s.provider
), imports AS (
    SELECT m.domain,i.provider,count(*) AS imported_sources
    FROM unique_members m JOIN imported_source i ON i.entity_id=m.id GROUP BY m.domain,i.provider
), images AS (
    SELECT m.domain,a->>'source' AS provider,count(DISTINCT m.id) AS artwork_entities,count(*) AS images
    FROM unique_members m CROSS JOIN LATERAL jsonb_array_elements(m.body->'artwork') a
    WHERE a->>'source' IS NOT NULL
    GROUP BY m.domain,a->>'source'
), providers AS (
    SELECT domain,provider,g.paused,coalesce(saved_entities,0) AS saved_entities,
        coalesce(saved_sources,0) AS saved_sources,coalesce(imported_sources,0) AS imported_sources,
        coalesce(artwork_entities,0) AS artwork_entities,coalesce(images,0) AS images,
        coalesce(pending,0) AS pending,coalesce(missing,0) AS missing,coalesce(failed,0) AS failed
    FROM source_totals FULL JOIN imports USING(domain,provider)
    FULL JOIN images USING(domain,provider) LEFT JOIN provider_gate g USING(provider)
), ranked AS (
    SELECT gaps.*,row_number() OVER (PARTITION BY domain,gap
        ORDER BY owner,id,parent,scheme,value) AS position
    FROM gaps
), grouped AS (
    SELECT domain,gap,count(*) AS total,
        coalesce(jsonb_agg(jsonb_strip_nulls(to_jsonb(ranked)-'position'-'domain'-'gap') ORDER BY position)
            FILTER (WHERE position>$6 AND position<=$6+$5),'[]'::jsonb) AS items,
        CASE WHEN count(*)>$6+$5 THEN $6+$5 END AS next_offset
    FROM ranked GROUP BY domain,gap
)
SELECT jsonb_build_object(
    'language',$1::text,'domain',$2::text,'id',$3::uuid,'limit',$5::bigint,'offset',$6::bigint,
    'owner_exists', $3 IS NULL OR EXISTS (SELECT FROM roots),
    'entities',coalesce((SELECT jsonb_agg(entities ORDER BY domain,kind) FROM entities),'[]'::jsonb),
    'screen_references',coalesce((SELECT jsonb_agg(refs ORDER BY domain,relation,kind,scheme,parent_scheme) FROM refs),'[]'::jsonb),
    'providers',coalesce((SELECT jsonb_agg(providers ORDER BY domain,provider) FROM providers),'[]'::jsonb),
    'gaps',coalesce((SELECT jsonb_agg(grouped ORDER BY domain,gap) FROM grouped),'[]'::jsonb)
), CASE WHEN $4 IS NOT NULL THEN ARRAY(SELECT id FROM unique_members) ELSE '{}'::uuid[] END
