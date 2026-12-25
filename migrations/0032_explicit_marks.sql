-- What a shop says of a song's words. Null: no shop says. In order, so that the
-- greatest of what several shops say is the one to believe.
CREATE TYPE explicit_mark AS ENUM ('not_explicit', 'clean', 'explicit');

-- songs holds the mark of the recording, relations that of a track on a shop's
-- release, where its list says. These are the busiest tables. An ALTER that waits
-- for its lock holds up every reader behind it, so it gives up after 15 seconds
-- and tries again.
DO $$
BEGIN
    FOR attempt IN 1..20 LOOP
        BEGIN
            SET LOCAL lock_timeout = '15s';
            ALTER TABLE songs ADD COLUMN explicit explicit_mark;
            ALTER TABLE relations ADD COLUMN explicit explicit_mark;
            RETURN;
        EXCEPTION WHEN lock_not_available THEN
            PERFORM pg_sleep(5);
        END;
    END LOOP;
    RAISE EXCEPTION 'songs and relations stayed locked';
END $$;
