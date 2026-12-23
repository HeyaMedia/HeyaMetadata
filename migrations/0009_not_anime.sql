-- A show that was once asked for as anime and as TV became one item, marked as
-- anime. One in English without an anime ID or genre is TV.
UPDATE shows s SET anime=false
WHERE s.anime
  AND (SELECT l.name FROM terms l WHERE l.id=s.language_id)='en'
  AND EXISTS (SELECT FROM sources x WHERE x.item_id=s.item_id AND x.state='ready')
  AND NOT EXISTS (SELECT FROM external_ids e WHERE e.item_id=s.item_id
                    AND e.provider IN ('anidb','anilist','mal'))
  AND NOT EXISTS (SELECT FROM item_genres ig JOIN genres g ON g.id=ig.genre_id
                  WHERE ig.item_id=s.item_id AND lower(g.name)='anime');
