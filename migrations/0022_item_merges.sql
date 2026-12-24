-- Which item another became part of, kept for good: the change feed forgets a
-- merge after 90 days, and an old address must still lead to the kept item.
-- No foreign keys: the old item is gone and the kept one may be merged later.
CREATE TABLE item_merges (
    old_uuid uuid PRIMARY KEY,
    new_uuid uuid NOT NULL,
    merged_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO item_merges(old_uuid,new_uuid,merged_at)
SELECT DISTINCT ON (item_uuid) item_uuid,merged_into,changed_at FROM changes
WHERE action='merged' AND merged_into IS NOT NULL
ORDER BY item_uuid,id DESC;

-- TVmaze answers saved until now carry no birthday, which keeps two people of
-- a name apart. One pair differs by it (read from the kept answers).
UPDATE items i SET date='1997-02-04' FROM external_ids x
WHERE x.item_id=i.id AND x.kind='person' AND x.provider='tvmaze' AND x.value='267419'
  AND i.date IS NULL;
