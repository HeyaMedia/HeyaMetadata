, music AS (
    SELECT s.id, s.kind, t.id AS target, t.kind AS target_kind, l->>'relation' AS rel
    FROM saved s
    JOIN projection p ON (s.id,s.language)=(p.entity_id,p.language)
    CROSS JOIN LATERAL jsonb_array_elements(p.links) l
    JOIN saved t ON t.id=(l->>'entity_id')::uuid
    WHERE s.kind IN ('artist','release_group','release','recording','work')
      AND t.kind IN ('release_group','release','recording','work')
), mapped AS (
    SELECT m.id AS parent,d.target AS child FROM saved m
      JOIN claim c ON c.entity_id=m.id AND c.scheme='thexem_order'
      JOIN dependency d ON d.source=m.id
      JOIN saved child ON child.id=d.target AND child.kind='anime_episode'
), edges(parent,child) AS (
    SELECT c.artist_id,c.child_id FROM credits c JOIN nodes n ON n.id=c.artist_id
    UNION
    SELECT id,target FROM music WHERE
        (kind='artist' AND ((rel='release_group' AND target_kind='release_group') OR
            (rel='store_release' AND target_kind='release') OR (rel='top_track' AND target_kind='recording')))
        OR (kind='release_group' AND target_kind='release' AND rel='release')
        OR (kind='release' AND target_kind='recording' AND rel IN ('track','store_track'))
        OR (kind='recording' AND target_kind='work' AND rel='work')
    UNION
    SELECT target,id FROM music WHERE
        (kind='release' AND rel='album' AND target_kind='release_group') OR
        (kind='recording' AND rel='release' AND target_kind='release') OR
        (kind='work' AND rel='recording' AND target_kind='recording')
    UNION
    -- A detail can arrive before its parent's explicit list contains it.
    SELECT coalesce(mapped.parent,season.id,show.id),s.id FROM saved s
    JOIN claim c ON c.entity_id=s.id AND c.scheme IN ('tmdb_order','thexem_order')
    JOIN claim root ON root.kind=CASE WHEN s.kind LIKE 'anime%' THEN 'anime' ELSE 'tv' END
         AND root.scheme='tmdb' AND root.value=split_part(c.value,'/',1)
    JOIN saved show ON show.id=root.entity_id
    LEFT JOIN claim sc ON s.kind IN ('episode','anime_episode')
         AND sc.kind=CASE WHEN s.kind='episode' THEN 'season' ELSE 'anime_season' END
         AND sc.scheme='tmdb_order' AND sc.value=split_part(c.value,'/',1)||'/'||split_part(c.value,'/',2)
    LEFT JOIN saved season ON season.id=sc.entity_id
    LEFT JOIN mapped ON mapped.child=s.id
    WHERE s.kind IN ('episode','season','anime_episode','anime_season')
)
, walk(id,depth,path) AS (
    SELECT $1::uuid,0,ARRAY[$1::uuid]
    UNION ALL
    SELECT next.id,w.depth+next.direction,w.path||next.id
    FROM walk w
    JOIN LATERAL (
        SELECT child AS id,1 AS direction FROM edges WHERE parent=w.id AND w.depth BETWEEN 0 AND 3
        UNION ALL SELECT parent,-1 FROM edges WHERE child=w.id AND w.depth BETWEEN -3 AND 0
    ) next ON NOT next.id=ANY(w.path)
), family AS (
    SELECT DISTINCT ON (id) id,depth,path FROM walk ORDER BY id,abs(depth) DESC,path
)
SELECT n.id,n.kind,coalesce(n.credit,p.body->>'title') AS title,
    p.body->>'date' AS date,p.body->'detail' AS detail,
    f.depth,f.path,p.body#>>'{ids,musicbrainz}' AS musicbrainz,
    (SELECT a FROM jsonb_array_elements(p.body->'artwork') a
     WHERE a->>'category' IN ('poster','movieposter','tvposter','still','front','cover','profile','artistthumb')
     ORDER BY CASE WHEN a->>'language' IN ('en','en-US') THEN 0 WHEN a->>'language' IS NULL THEN 1 ELSE 2 END,
       coalesce((a->>'likes')::bigint,0) DESC,
       CASE a->>'source' WHEN 'deezer' THEN 0 WHEN 'tidal' THEN 1 WHEN 'tmdb' THEN 2 ELSE 3 END,
       (a->>'width')::bigint DESC NULLS LAST,a->>'id' LIMIT 1) AS art
FROM family f JOIN nodes n ON f.id=n.id
LEFT JOIN projection p ON (p.entity_id,p.language)=(n.id,n.language)
ORDER BY f.depth, date, title, n.id
