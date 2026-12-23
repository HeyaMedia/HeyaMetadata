-- Put back the indexes and foreign keys that music.sql removed, one at a time.
-- It can be stopped and run again: what is back is skipped.

-- step: indexes and unique rules
DO $$ DECLARE r record; began timestamptz; BEGIN
    PERFORM set_config('maintenance_work_mem','2GB',false);
    PERFORM set_config('max_parallel_maintenance_workers','3',false);
    FOR r IN SELECT * FROM public.import_saved WHERE type IN ('i','u') ORDER BY type,tab,name LOOP
        began:=clock_timestamp();
        CONTINUE WHEN to_regclass(r.name) IS NOT NULL;
        EXECUTE r.make; COMMIT;
        RAISE NOTICE '% · % s', r.name, round(extract(epoch FROM clock_timestamp()-began)::numeric,1);
    END LOOP;
END $$;

-- step: foreign keys
DO $$ DECLARE r record; began timestamptz; BEGIN
    FOR r IN SELECT * FROM public.import_saved WHERE type='f' ORDER BY tab,name LOOP
        began:=clock_timestamp();
        CONTINUE WHEN EXISTS (SELECT 1 FROM pg_constraint WHERE conrelid=r.tab::regclass AND conname=r.name);
        BEGIN
            EXECUTE r.make;
            RAISE NOTICE '% % · % s', r.tab, r.name, round(extract(epoch FROM clock_timestamp()-began)::numeric,1);
        EXCEPTION WHEN foreign_key_violation THEN RAISE WARNING '% % FAILED: %', r.tab, r.name, sqlerrm;
        END;
        COMMIT;
    END LOOP;
END $$;

-- step: anything missing
SELECT s.tab,s.name FROM public.import_saved s
WHERE CASE WHEN s.type='f' THEN NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conrelid=s.tab::regclass AND c.conname=s.name) ELSE to_regclass(s.name) IS NULL END;

-- step: planner statistics, after the indexes because names are indexed by expression
ANALYZE items; ANALYZE tracks; ANALYZE links; ANALYZE titles; ANALYZE songs; ANALYZE releases; ANALYZE albums; ANALYZE artist_credit_names;
