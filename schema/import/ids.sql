-- Which new public ID replaces each old one. The media server's saved matches
-- are converted with this list once, before the old schema is removed.

-- step: empty
DROP TABLE IF EXISTS public.import_ids;

-- step: every old ID with the ID it was merged into
CREATE TABLE public.import_ids AS
WITH RECURSIVE r AS (
    SELECT id AS old,id AS last,redirect,kind,0 AS depth FROM public.entity
    UNION ALL
    SELECT r.old,e.id,e.redirect,e.kind,r.depth+1 FROM r JOIN public.entity e ON e.id=r.redirect WHERE r.depth<10
)
SELECT old,last,kind,NULL::uuid AS new,NULL::text AS how FROM r WHERE redirect IS NULL;

-- step: number
ALTER TABLE public.import_ids ADD PRIMARY KEY (old);

-- step: by MusicBrainz ID
UPDATE public.import_ids m SET new=i.uuid,how='musicbrainz'
FROM public.claim c JOIN items i ON i.uuid=CASE WHEN c.value ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' THEN c.value::uuid END
WHERE c.entity_id=m.last AND c.scheme='musicbrainz'
  AND i.kind::text=CASE m.kind WHEN 'release_group' THEN 'album' WHEN 'recording' THEN 'song' ELSE m.kind END;

-- step: by another ID, when all of them lead to one item
UPDATE public.import_ids m SET new=x.new,how='id' FROM (
    SELECT m.old,min(i.uuid::text)::uuid AS new FROM public.import_ids m
    JOIN public.claim c ON c.entity_id=m.last
    JOIN external_ids e ON e.provider=c.scheme AND e.value=c.value
      AND e.kind::text=CASE m.kind WHEN 'release_group' THEN 'album' WHEN 'recording' THEN 'song' WHEN 'tv' THEN 'show' WHEN 'anime' THEN 'show'
        WHEN 'anime_season' THEN 'season' WHEN 'anime_episode' THEN 'episode' WHEN 'network' THEN 'company' ELSE m.kind END
    JOIN items i ON i.id=e.item_id
    WHERE m.new IS NULL GROUP BY 1 HAVING count(DISTINCT i.id)=1
) x WHERE x.old=m.old;

-- step: result
SELECT kind,count(*) AS all,count(new) AS found,count(*) FILTER (WHERE how='musicbrainz') AS mb,count(*) FILTER (WHERE how='id') AS id FROM public.import_ids GROUP BY 1 ORDER BY 2 DESC;

-- step: claims of what is left
SELECT m.kind,c.scheme,count(*),min(c.value) AS example FROM public.import_ids m LEFT JOIN public.claim c ON c.entity_id=m.last WHERE m.new IS NULL GROUP BY 1,2 ORDER BY 3 DESC LIMIT 22;
