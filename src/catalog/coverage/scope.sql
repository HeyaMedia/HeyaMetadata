-- Roots are the explicit owners. Only typed screen and discography edges extend this
-- scope, at most from a series to its episodes or an artist to edition tracks.
WITH roots AS MATERIALIZED (
    SELECT e.id, e.kind, CASE WHEN e.kind IN ('artist','release_group','release')
        THEN 'music' ELSE e.kind END AS domain, p.body, p.links
    FROM entity e
    LEFT JOIN LATERAL (
        SELECT body, links FROM projection WHERE entity_id=e.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p ON true
    WHERE NOT e.retired AND e.redirect IS NULL
      AND ($4::uuid[] IS NULL OR e.id=ANY($4))
      AND e.kind IN ('movie','tv','anime','artist','release_group','release')
      AND ($2::text IS NULL OR CASE WHEN e.kind IN ('artist','release_group','release')
          THEN 'music' ELSE e.kind END=$2)
      -- A credit-only stub can be inspected explicitly. It is not a
      -- separate top-level library owner in a general coverage report.
      AND (($3::uuid IS NULL AND p.body IS NOT NULL) OR e.id=$3)
), root_links AS MATERIALIZED (
    SELECT r.id AS owner, r.kind AS owner_kind, c.entity_id AS id, c.kind, c.scheme, c.value,
           l->>'relation' AS relation, l->>'title' AS title
    FROM roots r
    CROSS JOIN LATERAL jsonb_array_elements(r.links) l
    JOIN claim c ON (c.kind,c.scheme,c.value)=(l#>>'{target,kind}',l#>>'{target,scheme}',l#>>'{target,value}')
        AND c.entity_id=(l->>'entity_id')::uuid
    JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
    WHERE l->>'relation' IN ('season','episode','release_group','store_release','release')
), seasons AS (
    SELECT owner, owner AS parent, id, kind, scheme, value, 'season' AS relation, title,
           NULL::text AS parent_scheme, NULL::text AS parent_value
    FROM root_links
    WHERE relation='season' AND (owner_kind,kind) IN (('tv','season'),('anime','anime_season'))
), episodes AS (
    SELECT s.owner, s.id AS parent, c.entity_id AS id, c.kind, c.scheme, c.value,
           'season_episode' AS relation, l->>'title' AS title, s.scheme AS parent_scheme, s.value AS parent_value
    FROM seasons s
    CROSS JOIN LATERAL (
        SELECT links FROM projection WHERE entity_id=s.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p
    CROSS JOIN LATERAL jsonb_array_elements(p.links) l
    JOIN claim c ON (c.kind,c.scheme,c.value)=(l#>>'{target,kind}',l#>>'{target,scheme}',l#>>'{target,value}')
        AND c.entity_id=(l->>'entity_id')::uuid
    JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
    WHERE l->>'relation'='episode' AND (s.kind,c.kind) IN (('season','episode'),('anime_season','anime_episode'))
    UNION ALL
    SELECT owner, owner, id, kind, scheme, value, 'series_episode', title, NULL, NULL
    FROM root_links
    WHERE relation='episode' AND (owner_kind,kind) IN (('tv','episode'),('anime','anime_episode'))
), artist_albums AS (
    SELECT owner, id, kind, title
    FROM root_links WHERE owner_kind='artist' AND (relation,kind) IN
        (('release_group','release_group'),('store_release','release'),('release','release'))
    UNION ALL
    -- Detail can arrive before an artist's discography has been requested.
    SELECT r.id, e.id, e.kind, p.body->>'title'
    FROM roots r JOIN dependency d ON d.target=r.id
    JOIN entity e ON e.id=d.source AND e.kind IN ('release_group','release')
        AND NOT e.retired AND e.redirect IS NULL
    CROSS JOIN LATERAL (
        SELECT body, links FROM projection WHERE entity_id=e.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p
    WHERE r.kind='artist' AND EXISTS (
        SELECT FROM claim c WHERE c.entity_id=r.id AND p.links @> jsonb_build_array(
            jsonb_build_object('relation','artist_credit','entity_id',r.id,'target',
                jsonb_build_object('kind',r.kind,'scheme',c.scheme,'value',c.value)))
    )
), album_groups AS (
    SELECT owner, id FROM artist_albums WHERE kind='release_group'
    UNION SELECT id, id FROM roots WHERE kind='release_group'
), editions AS (
    SELECT g.owner, g.id AS album, c.entity_id AS id, l->>'title' AS title
    FROM album_groups g
    CROSS JOIN LATERAL (
        SELECT links FROM projection WHERE entity_id=g.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p
    CROSS JOIN LATERAL jsonb_array_elements(p.links) l
    JOIN claim c ON (c.kind,c.scheme,c.value)=(l#>>'{target,kind}',l#>>'{target,scheme}',l#>>'{target,value}')
        AND c.entity_id=(l->>'entity_id')::uuid
    JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
    WHERE l->>'relation'='release' AND c.kind='release'
    UNION ALL
    SELECT g.owner, g.id, e.id, p.body->>'title'
    FROM album_groups g JOIN dependency d ON d.target=g.id
    JOIN entity e ON e.id=d.source AND e.kind='release' AND NOT e.retired AND e.redirect IS NULL
    CROSS JOIN LATERAL (
        SELECT body, links FROM projection WHERE entity_id=e.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p
    WHERE EXISTS (
        SELECT FROM claim c WHERE c.entity_id=g.id AND p.links @> jsonb_build_array(
            jsonb_build_object('relation','album','entity_id',g.id,'target',
                jsonb_build_object('kind',c.kind,'scheme',c.scheme,'value',c.value)))
    )
), screen_refs AS MATERIALIZED (
    SELECT DISTINCT ON (owner,parent,id,scheme,value) * FROM (
        SELECT * FROM seasons UNION ALL SELECT * FROM episodes
    ) refs ORDER BY owner,parent,id,scheme,value,title
), membership AS (
    SELECT owner,id,kind,title FROM screen_refs
    UNION ALL SELECT owner,id,kind,title FROM artist_albums
    UNION ALL SELECT owner,id,'release',title FROM editions
    UNION ALL SELECT id,id,kind,body->>'title' FROM roots
), albums_and_shows AS MATERIALIZED (
    SELECT DISTINCT ON (m.owner,m.id) m.owner,m.id,m.kind,r.domain,
        coalesce(p.body->>'title',m.title) AS title,p.body,p.links
    FROM membership m JOIN roots r ON r.id=m.owner
    LEFT JOIN LATERAL (
        SELECT body, links FROM projection WHERE entity_id=m.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p ON true
    ORDER BY m.owner,m.id,m.title NULLS LAST
), recordings AS (
    -- Deduplicate appearances on more than one edition, per owner. The
    -- track position and medium belong to the edition, not the recording.
    SELECT DISTINCT ON (m.owner,c.entity_id) m.owner,c.entity_id AS id,c.kind,m.domain,
        l->>'title' AS title
    FROM albums_and_shows m
    CROSS JOIN LATERAL jsonb_array_elements(m.links) l
    JOIN claim c ON (c.kind,c.scheme,c.value)=(l#>>'{target,kind}',l#>>'{target,scheme}',l#>>'{target,value}')
        AND c.entity_id=(l->>'entity_id')::uuid
    JOIN entity e ON e.id=c.entity_id AND NOT e.retired AND e.redirect IS NULL
    WHERE m.kind='release' AND c.kind='recording' AND l->>'relation' IN ('track','store_track')
    ORDER BY m.owner,c.entity_id,m.id,l->>'title'
), members AS MATERIALIZED (
    SELECT * FROM albums_and_shows
    UNION ALL
    SELECT t.owner,t.id,t.kind,t.domain,coalesce(p.body->>'title',t.title),p.body,p.links
    FROM recordings t LEFT JOIN LATERAL (
        SELECT body, links FROM projection WHERE entity_id=t.id
        ORDER BY (language=$1) DESC, (language='und') DESC, (language='en-US') DESC, language LIMIT 1
    ) p ON true
), gaps AS (
    SELECT m.domain, CASE WHEN r.relation='season' THEN 'season_metadata' ELSE 'episode_detail' END AS gap,
           m.owner,m.id,m.kind,m.title,r.parent,r.scheme,r.value,r.parent_scheme,r.parent_value
    FROM screen_refs r JOIN members m USING(owner,id)
    WHERE (m.body#>>'{detail,kind}') IS DISTINCT FROM m.kind
    UNION ALL
    SELECT domain, 'artist_discography', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members m WHERE kind='artist' AND NOT EXISTS (SELECT FROM artist_albums WHERE owner=m.id)
    UNION ALL
    SELECT domain, 'artist_release_groups', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members m WHERE kind='artist' AND body IS NOT NULL
      AND EXISTS (SELECT FROM claim c WHERE c.entity_id=m.id AND scheme='musicbrainz')
      AND (
          body#>>'{metrics,musicbrainz.release_groups.total}' IS NULL
          OR coalesce((body#>>'{metrics,musicbrainz.release_groups.through}')::numeric,0)
              < (body#>>'{metrics,musicbrainz.release_groups.total}')::numeric
      )
    UNION ALL
    SELECT domain, 'album_editions', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members m WHERE kind='release_group'
      AND NOT EXISTS (SELECT FROM editions WHERE owner=m.owner AND album=m.id)
    UNION ALL
    SELECT domain, 'album_track_detail', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members
    WHERE kind='release' AND (links IS NULL
        OR NOT links @? '$[*] ? ((@.relation == "track" || @.relation == "store_track") && @.target.kind == "recording")'
        OR EXISTS (
            SELECT FROM jsonb_array_elements(body#>'{detail,data,media}') medium
            WHERE (medium->>'track_count')::int > (
                SELECT count(*) FROM jsonb_array_elements(links) l
                WHERE l->>'relation'='track' AND l->>'medium'=medium->>'position'
            )
        ))
    UNION ALL
    SELECT domain, 'recording_detail', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members WHERE kind='recording' AND (body#>>'{detail,kind}') IS DISTINCT FROM kind
    UNION ALL
    SELECT domain, 'artwork', owner, id, kind, title, NULL, NULL, NULL, NULL, NULL
    FROM members WHERE kind IN ('movie','tv','anime','artist') AND body IS NOT NULL
      AND NOT coalesce(body->'artwork' @? '$[*] ? (@.path != "")',false)
    UNION ALL
    -- Only direct claims on a published owner qualify. A known miss or
    -- rejected identity is an observation too, never a new backfill target.
    SELECT r.domain, 'provider_'||cap.provider, r.id,r.id,r.kind,r.body->>'title',
           NULL,NULL,NULL,NULL,NULL
    FROM roots r
    CROSS JOIN LATERAL (VALUES
        ('wikidata','wikidata',true),
        ('tvdb','tvdb',r.kind IN ('movie','tv','anime')),
        ('omdb','imdb',r.kind IN ('movie','tv','anime')),
        ('discogs','discogs',r.kind='artist'),
        ('tidal','tidal',r.kind='artist'),
        ('fanart',CASE r.kind WHEN 'movie' THEN 'tmdb' WHEN 'artist' THEN 'musicbrainz' ELSE 'tvdb' END,
            r.body->'artwork' @? '$[*] ? (@.path != "")')
    ) cap(provider,scheme,eligible)
    WHERE r.kind IN ('movie','tv','anime','artist') AND r.body IS NOT NULL AND cap.eligible
      AND EXISTS (SELECT FROM claim c WHERE c.entity_id=r.id AND c.scheme=cap.scheme)
      AND NOT EXISTS (SELECT FROM source_record s WHERE s.entity_id=r.id AND s.provider=cap.provider)
      AND NOT EXISTS (SELECT FROM imported_source i WHERE i.entity_id=r.id AND i.provider=cap.provider)
)
