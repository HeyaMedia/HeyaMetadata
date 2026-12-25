-- Puts back one pair that was joined, from its file. Run it with the file as the
-- setting heya.pair, in one transaction:
--
--   { printf 'SELECT set_config($$heya.pair$$, $pair$'; cat <store uuid>.json
--     printf '$pair$, false);\n'; cat restore.sql; } |
--     psql --single-transaction -v ON_ERROR_STOP=1 <database>
--
-- Media servers have already been told of the join. They keep reaching the
-- MusicBrainz record until they read the artist again.
SET LOCAL search_path=heya,public;
SET LOCAL timezone='UTC';
DO $restore$
DECLARE
    p jsonb := current_setting('heya.pair')::jsonb;
    f int := (p->'from'->>'id')::int;
    i int := (p->'into'->>'id')::int;
    t record;
    r jsonb;
    moved jsonb;
    c text;
    sets text;
    n bigint;
BEGIN
    -- Its picture and description come after the rows that hold them.
    INSERT INTO items OVERRIDING SYSTEM VALUE
    SELECT * FROM jsonb_populate_record(NULL::items,
        (p->'from') || '{"overview_id":null,"image_id":null}');
    FOR t IN SELECT key, value FROM jsonb_each(p->'tables') ORDER BY key<>'artists', key LOOP
        SELECT string_agg(format('%I=($1->>%L)::int', x, x), ',')
            INTO sets FROM jsonb_array_elements_text(t.value->'columns') x;
        FOR r IN SELECT jsonb_array_elements(t.value->'moved') LOOP
            moved := r;
            FOR c IN SELECT jsonb_array_elements_text(t.value->'columns') LOOP
                IF (moved->>c)::int = f THEN
                    moved := jsonb_set(moved, ARRAY[c], to_jsonb(i));
                END IF;
            END LOOP;
            n := 0;
            -- A row that the other record had before stays where it is.
            IF NOT EXISTS (SELECT FROM jsonb_array_elements(t.value->'kept') k WHERE k = moved) THEN
                EXECUTE format('UPDATE %I x SET %s WHERE to_jsonb(x)=$2', t.key, sets)
                    USING r, moved;
                GET DIAGNOSTICS n = ROW_COUNT;
            END IF;
            IF n = 0 THEN
                EXECUTE format(
                    'INSERT INTO %I OVERRIDING SYSTEM VALUE
                     SELECT * FROM jsonb_populate_record(NULL::%I,$1) ON CONFLICT DO NOTHING',
                    t.key, t.key) USING r;
            END IF;
        END LOOP;
    END LOOP;
    UPDATE items SET overview_id=(p->'from'->>'overview_id')::bigint,
        image_id=(p->'from'->>'image_id')::bigint WHERE id=f;
    -- It may have taken the other's picture.
    UPDATE items SET image_id=(p->'into'->>'image_id')::bigint WHERE id=i;
    DELETE FROM item_merges WHERE old_uuid=(p->'from'->>'uuid')::uuid;
END
$restore$;
