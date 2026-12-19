SELECT g.gap,g.id,g.kind,g.title,g.scheme,g.value,g.parent_scheme,g.parent_value,
       (SELECT value FROM claim WHERE entity_id=g.owner AND scheme='tmdb') AS root_tmdb,
       CASE WHEN g.gap='artist_release_groups' THEN (
           SELECT m.body#>>'{metrics,musicbrainz.release_groups.through}'
           FROM members m WHERE m.owner=g.owner AND m.id=g.id
       ) END AS release_groups_through,
       coalesce((SELECT jsonb_object_agg(c.scheme,c.value) FROM claim c WHERE c.entity_id=g.id),
           '{}'::jsonb) AS ids
FROM gaps g
ORDER BY CASE g.gap WHEN 'season_metadata' THEN 0 WHEN 'episode_detail' THEN 1
         WHEN 'artist_release_groups' THEN 0 WHEN 'artist_discography' THEN 1 ELSE 2 END,
         g.gap,g.id,g.parent,g.scheme,g.value
