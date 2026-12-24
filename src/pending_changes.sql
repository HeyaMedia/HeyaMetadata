CREATE TEMPORARY TABLE pending_change(
    item_uuid uuid NOT NULL, action text NOT NULL, merged_into uuid
) ON COMMIT DELETE ROWS;
CREATE FUNCTION pg_temp.number_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE position bigint;
BEGIN
    UPDATE service SET last_change=last_change+1 RETURNING last_change INTO position;
    -- One row for an item. The row of `service` that is locked above lets one
    -- commit at a time do this, so two of them cannot deadlock here.
    DELETE FROM changes WHERE item_uuid=NEW.item_uuid AND action='changed';
    INSERT INTO changes(id,item_uuid,action,merged_into)
        VALUES (position,NEW.item_uuid,NEW.action,NEW.merged_into);
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER number_change AFTER INSERT ON pending_change
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION pg_temp.number_change();
