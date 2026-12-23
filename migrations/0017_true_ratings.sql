-- An item's own rating was a copy that nothing read, and the import gave 10 to
-- everything without one. The table of ratings has the real values.
ALTER TABLE items DROP COLUMN rating;

-- TMDB says 0 where nobody voted. Remove those, and tell media servers.
CREATE TEMPORARY TABLE unrated ON COMMIT DROP AS
    WITH gone AS (DELETE FROM ratings WHERE provider = 'tmdb' AND value = 0 RETURNING item_id)
    SELECT DISTINCT i.id, i.uuid FROM gone JOIN items i ON i.id = gone.item_id;
UPDATE items SET changed_at = now() WHERE id IN (SELECT id FROM unrated);
WITH numbered AS (
    UPDATE service SET last_change = last_change + (SELECT count(*) FROM unrated)
    RETURNING last_change
)
INSERT INTO changes (id, item_uuid, action)
SELECT n.last_change - row_number() OVER (ORDER BY u.id) + 1, u.uuid, 'changed'
FROM unrated u CROSS JOIN numbered n;
