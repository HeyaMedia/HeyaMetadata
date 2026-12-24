-- The conversion of the old data stored "no language" of a source as the
-- language term und. The service stores and looks up no language as NULL, so no
-- request found these rows, and many of them got a second row with NULL.
-- Sources are not part of a document: no item changes here.
--
-- The counts are those of 24 December 2026. They move while the service runs.
LOCK TABLE sources IN SHARE ROW EXCLUSIVE MODE;

-- A second row that is not answered, failed or is older takes the answer of the
-- und row (4,887 rows). A request that waits for it then goes on.
WITH moved AS (
    UPDATE sources b
    SET state = 'ready', checked_at = a.checked_at, changed_at = a.changed_at,
        item_id = coalesce(b.item_id, a.item_id),
        attempts = 0, error = NULL, retry_at = NULL, lease_until = NULL
    FROM sources a
    WHERE a.language_id = (SELECT id FROM terms WHERE family = 'language' AND code = 'und')
      AND a.state = 'ready' AND b.language_id IS NULL
      AND (b.provider, b.section, b.key) = (a.provider, a.section, a.key)
      AND (b.state IN ('waiting', 'running', 'failed') OR b.checked_at < a.checked_at)
    RETURNING a.id AS old, b.id AS twin
)
INSERT INTO answers AS x (source_id, received_at, checksum, body)
SELECT m.twin, o.received_at, o.checksum, o.body
FROM moved m JOIN answers o ON o.source_id = m.old
ON CONFLICT (source_id) DO UPDATE
    SET received_at = excluded.received_at, checksum = excluded.checksum,
        body = excluded.body
    WHERE x.received_at < excluded.received_at;

-- Every und row with a second row is now spare (36,715 rows).
DELETE FROM sources a
WHERE a.language_id = (SELECT id FROM terms WHERE family = 'language' AND code = 'und')
  AND EXISTS (SELECT FROM sources b
              WHERE b.language_id IS NULL
                AND (b.provider, b.section, b.key) = (a.provider, a.section, a.key));

-- The rest have no second row (81,635 rows).
UPDATE sources SET language_id = NULL
WHERE language_id = (SELECT id FROM terms WHERE family = 'language' AND code = 'und');
