, credit_dates AS (
    SELECT c.artist_id, max(nullif(p.body->>'date','')) AS latest
    FROM credits c JOIN saved s ON s.id=c.child_id
    JOIN projection p ON (p.entity_id,p.language)=(s.id,s.language)
    WHERE $2='music' AND c.kind IN ('release_group','release')
      AND p.body->>'date' <= to_char(CURRENT_DATE,'YYYY-MM-DD')
    GROUP BY c.artist_id
), screen_credits AS (
    SELECT DISTINCT ON (c.entity_id) c.entity_id AS id, c.kind, NULL::text AS language, l->>'title' AS credit,
        count(*) OVER (PARTITION BY c.entity_id) AS mentions,
        CASE WHEN c.scheme='tmdb' THEN nullif(l->>'image','') END AS photo
    FROM saved s JOIN projection p ON (s.id,s.language)=(p.entity_id,p.language)
    CROSS JOIN LATERAL jsonb_array_elements(p.links) l
    JOIN claim c ON (c.kind,c.scheme,c.value)=(l#>>'{target,kind}',l#>>'{target,scheme}',l#>>'{target,value}')
        AND c.entity_id=(l->>'entity_id')::uuid
    JOIN entity e ON c.entity_id=e.id AND NOT e.retired AND e.redirect IS NULL
    WHERE s.kind IN ('movie','tv','anime','season','anime_season','episode','anime_episode')
      AND (($2='people' AND c.kind='person' AND l->>'relation' IN ('cast','guest_stars','crew','creator'))
        OR ($2='collections' AND c.kind='collection' AND l->>'relation'='collection')
        OR ($2='' AND $1<>'' AND c.kind='person' AND l->>'relation' IN ('cast','guest_stars')))
      AND NOT EXISTS (SELECT FROM saved WHERE id=c.entity_id)
    ORDER BY c.entity_id,(nullif(l->>'image','') IS NOT NULL) DESC,l->>'title',s.id
), browsable AS (
    SELECT n.*,0::bigint AS mentions,NULL::text AS photo FROM nodes n
    UNION ALL SELECT * FROM screen_credits
), entries AS (
    SELECT n.id,n.kind,n.credit,n.language,n.photo,n.mentions,coalesce(n.credit,p.body->>'title') AS title,
        CASE WHEN $1='' OR lower(coalesce(n.credit,p.body->>'title'))=$1
            OR ($8<>'' AND regexp_replace(lower(coalesce(n.credit,p.body->>'title')),'[^[:alnum:]]','','g')=$8)
            THEN 0 WHEN $8=ANY(p.names) THEN 1 ELSE 2 END AS relevance,
        left(p.body->>'date',4) AS year,
        -- An artist's own date is often their birthday or formation date.
        CASE WHEN $2='music' AND n.kind='artist' THEN greatest(cd.latest, (
            SELECT max(nullif(l->>'date','')) FROM jsonb_array_elements(p.links) l
            WHERE l->>'relation' IN ('release_group','release','store_release')
              AND l->>'date' <= to_char(CURRENT_DATE,'YYYY-MM-DD')
        )) ELSE nullif(p.body->>'date','') END AS sort_date,
        CASE n.kind WHEN 'movie' THEN 1 WHEN 'tv' THEN 2 WHEN 'anime' THEN 3 WHEN 'artist' THEN 4 WHEN 'person' THEN 5 ELSE 6 END AS rank
    FROM browsable n LEFT JOIN projection p ON (p.entity_id,p.language)=(n.id,n.language)
    LEFT JOIN credit_dates cd ON cd.artist_id=n.id
    -- $9 is a genre in lower case.
    WHERE (($1='' AND ($3<>'' OR n.kind IN ('movie','tv','anime','artist','person','collection','book','audiobook')))
        OR ($1<>'' AND (n.kind IN ('movie','tv','anime','artist','person','book','audiobook') OR ($2='collections' AND n.kind='collection'))))
      AND ($9='' OR EXISTS(SELECT 1 FROM jsonb_array_elements_text(p.body->'genres') g WHERE lower(g)=$9))
      AND ($1='' OR n.id=ANY($7) OR strpos(lower(n.credit),$1)>0
          OR ($8<>'' AND strpos(regexp_replace(lower(n.credit),'[^[:alnum:]]','','g'),$8)>0) OR EXISTS (
          SELECT 1 FROM projection lang CROSS JOIN LATERAL unnest(lang.names) a
          WHERE lang.entity_id=n.id AND (strpos(a,$1)>0 OR ($8<>'' AND strpos(a,$8)>0)))
          OR EXISTS(SELECT 1 FROM claim WHERE entity_id=n.id AND lower(value)=$1) OR n.id::text=$1)
      AND ($2='' OR (CASE
          WHEN n.kind='movie' THEN 'movies' WHEN n.kind='collection' THEN 'collections'
          WHEN n.kind IN ('tv','season','episode') THEN 'tv'
          WHEN n.kind IN ('anime','anime_season','anime_episode') THEN 'anime'
          WHEN n.kind IN ('book','audiobook') THEN 'books'
          WHEN n.kind='person' THEN 'people' ELSE 'music' END)=$2)
      AND ($3='' OR EXISTS(SELECT 1 FROM source_record r WHERE r.entity_id=n.id AND r.provider=$3 AND r.document IS NOT NULL)
          OR EXISTS(SELECT 1 FROM imported_source i WHERE i.entity_id=n.id AND i.provider=$3))
), page AS (
    SELECT *,count(*) OVER () AS total,row_number() OVER (ORDER BY relevance,
        CASE WHEN $4='category' THEN rank END,
        CASE WHEN $4='category' AND $2='people' THEN photo IS NULL AND credit IS NOT NULL END,
        CASE WHEN $4='category' AND $2='people' THEN mentions END DESC,
        CASE WHEN $4='newest' THEN sort_date END DESC NULLS LAST,
        CASE WHEN $4='oldest' THEN sort_date END ASC NULLS LAST,
        lower(title),id) AS pos
    FROM entries ORDER BY pos LIMIT $5 OFFSET $6
)
SELECT s.id,s.kind,s.title,s.year,s.sort_date,s.total,p.body->'detail' AS detail,
    CASE WHEN pg_input_is_valid(p.body#>>'{ids,musicbrainz}','uuid')
         THEN (p.body#>>'{ids,musicbrainz}')::uuid
         WHEN s.kind='artist' THEN (SELECT CASE WHEN pg_input_is_valid(value,'uuid') THEN value::uuid END
             FROM claim WHERE entity_id=s.id AND scheme='musicbrainz') END AS mbid,
    p.body->>'overview' AS overview, p.body->'genres' AS genres,p.body->'ratings' AS ratings,
    coalesce(CASE WHEN s.photo IS NOT NULL THEN jsonb_build_array(jsonb_build_object(
        'id',s.id,'source','tmdb','path',s.photo,
        'category',CASE WHEN s.kind='person' THEN 'profile' ELSE 'poster' END)) END,
        (SELECT jsonb_agg(a) FROM (
        (SELECT a FROM jsonb_array_elements(p.body->'artwork') a
        WHERE a->>'category' IN ('poster','movieposter','tvposter','still','front','cover','profile','artistthumb')
        ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 WHEN a->>'language' IS NULL THEN 1 ELSE 2 END,
            coalesce((a->>'likes')::bigint,0) DESC,
            CASE a->>'source' WHEN 'deezer' THEN 0 WHEN 'tidal' THEN 1 WHEN 'tmdb' THEN 2 WHEN 'discogs' THEN 4 ELSE 3 END,
            (a->>'width')::bigint DESC NULLS LAST,a->>'id' LIMIT 8)
        UNION ALL
        (SELECT a FROM jsonb_array_elements(p.body->'artwork') a
        WHERE a->>'category' IN ('backdrop','artistbackground','artist4kbackground','moviebackground','movie4kbackground','showbackground','show4kbackground')
          AND a->>'language' IS NULL
        ORDER BY (a->>'source'='tmdb') DESC,coalesce((a->>'likes')::bigint,0) DESC,
            (a->>'width')::bigint DESC NULLS LAST,a->>'id' LIMIT 8)
        UNION ALL
        -- Only the unfiltered first page has a spotlight. Give logos a
        -- separate bound so a long artwork list cannot displace the poster.
        (SELECT a FROM jsonb_array_elements(p.body->'artwork') a
        WHERE $1='' AND $2='' AND $3='' AND $9='' AND $4='category' AND $6=0
          AND (a->>'category' LIKE '%logo' OR a->>'path' LIKE '%/clearlogo%/%')
          AND coalesce(a->>'language','') IN ('en','en-US','','und','00','xx')
        ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 ELSE 1 END,
            coalesce((a->>'likes')::bigint,0) DESC, (a->>'category' LIKE 'hd%') DESC,
            (a->>'width')::bigint DESC NULLS LAST,a->>'id' LIMIT 24)
    ) art),'[]'::jsonb) AS art,
    (SELECT count(*) FROM (SELECT provider FROM source_record WHERE entity_id=s.id AND document IS NOT NULL
        UNION SELECT provider FROM imported_source WHERE entity_id=s.id) providers) AS providers
FROM page s LEFT JOIN projection p ON (p.entity_id,p.language)=(s.id,s.language) ORDER BY s.pos
