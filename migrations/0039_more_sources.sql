-- More sources of music facts, such as TheAudioDB and Genius: how each of them is
-- doing, which record it has for an item, and the kinds of fact that no table
-- has yet. Texts, pictures, moods and the like go to the tables that are there,
-- once the source may be shown. Until then its kept answers hold them.
--
-- A request stands in `sources` and its answer in `answers`, as for the others,
-- but without `item_id`: `source_records` names the item. Deleting the row in
-- `sources` takes the answer and what is written here along.
--
-- It only adds. The references to busy tables need a short lock there. It gives
-- up after 15 seconds and tries again, so that nobody waits behind it for long.
DO $$
BEGIN
    FOR attempt IN 1..20 LOOP
        BEGIN
            SET LOCAL lock_timeout = '15s';

            ---------------------------------------------- how a source is doing

            CREATE TABLE source_rules (
                provider text PRIMARY KEY REFERENCES providers,
                public boolean NOT NULL DEFAULT false, -- its terms allow showing it to everyone
                keep_days integer CHECK (keep_days > 0), -- empty: it may be kept for good
                closed_at timestamptz, -- it closed itself, and is tried now and then
                closed_for text,
                good_tries smallint NOT NULL DEFAULT 0, -- in a row, since it closed
                CHECK ((closed_at IS NULL) = (closed_for IS NULL))
            );
            -- The last requests of each source, to notice that its answers change.
            CREATE TABLE source_reads (
                id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                read_at timestamptz NOT NULL DEFAULT now(),
                expected smallint NOT NULL DEFAULT 0, -- fields that such a record usually fills
                filled smallint NOT NULL DEFAULT 0,
                provider text NOT NULL REFERENCES providers,
                section text NOT NULL,
                outcome text NOT NULL CHECK (outcome IN ('good','missing','broken','robot_check'))
            );
            CREATE INDEX ON source_reads (provider, id);
            -- Answers that broke the contract. Nothing of them was used.
            CREATE TABLE refused_answers (
                id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                refused_at timestamptz NOT NULL DEFAULT now(),
                provider text NOT NULL REFERENCES providers,
                section text NOT NULL,
                key text NOT NULL,
                reason text NOT NULL,
                body bytea STORAGE EXTERNAL NOT NULL -- compressed
            );
            CREATE INDEX ON refused_answers (provider, id);
            -- Well-known records that are read every day and compared.
            CREATE TABLE source_canaries (
                provider text REFERENCES providers,
                name text,
                checked_at timestamptz NOT NULL DEFAULT now(),
                difference text, -- empty: as expected
                PRIMARY KEY (provider, name)
            );

            ---------------------------------------------- what it has for an item

            -- The record that a source has for an item, and how that was proven.
            CREATE TABLE source_records (
                source_id integer PRIMARY KEY REFERENCES sources ON DELETE CASCADE,
                item_id integer NOT NULL REFERENCES items ON DELETE CASCADE,
                read_at timestamptz NOT NULL DEFAULT now(), -- `keep_days` count from here
                provider text NOT NULL REFERENCES providers,
                matched_by text NOT NULL CHECK (matched_by IN ('id','isrc','link','name')),
                external_id text NOT NULL, -- its own ID there
                title text NOT NULL,
                url text,
                -- What no other table has room for. Empty: it does not say.
                sales bigint,
                members smallint,
                has_lyrics boolean -- there are some; the text itself is never kept
            );
            CREATE INDEX ON source_records (item_id, provider);
            -- Another record that this one samples, covers or remixes.
            CREATE TABLE source_relations (
                source_id integer REFERENCES source_records ON DELETE CASCADE,
                item_id integer REFERENCES items ON DELETE SET NULL, -- once it is proven
                type text,
                external_id text,
                title text NOT NULL,
                artists text,
                url text,
                PRIMARY KEY (source_id, type, external_id)
            );
            CREATE INDEX ON source_relations (item_id) WHERE item_id IS NOT NULL;

            ---------------------------------------------- concerts and news

            CREATE TABLE source_concerts (
                id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                source_id integer NOT NULL REFERENCES source_records ON DELETE CASCADE,
                day date NOT NULL, -- at the place
                starts_at timestamptz,
                external_id text NOT NULL,
                status text NOT NULL CHECK (status IN ('planned','moved','postponed','cancelled','over')),
                title text,
                tour text,
                venue text,
                city text,
                country text CHECK (country ~ '^[A-Z]{2}$'),
                url text,
                UNIQUE (source_id, external_id)
            );
            CREATE TABLE source_concert_songs (
                concert_id integer REFERENCES source_concerts ON DELETE CASCADE,
                item_id integer REFERENCES items ON DELETE SET NULL, -- once it is proven
                position smallint,
                tape boolean NOT NULL DEFAULT false, -- played from a tape, not by them
                part text, -- such as an encore
                title text NOT NULL,
                original_artist text, -- of a cover
                note text,
                PRIMARY KEY (concert_id, position)
            );
            CREATE INDEX ON source_concert_songs (item_id) WHERE item_id IS NOT NULL;
            -- A feed is one request in `sources`. Never the article itself.
            CREATE TABLE source_news (
                id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                source_id integer NOT NULL REFERENCES sources ON DELETE CASCADE,
                published_at timestamptz NOT NULL,
                url text NOT NULL,
                title text NOT NULL,
                summary text,
                picture_url text,
                UNIQUE (source_id, url)
            );
            CREATE TABLE source_news_items (
                news_id integer REFERENCES source_news ON DELETE CASCADE,
                item_id integer REFERENCES items ON DELETE CASCADE,
                PRIMARY KEY (news_id, item_id)
            );
            CREATE INDEX ON source_news_items (item_id);
            RETURN;
        EXCEPTION WHEN lock_not_available THEN
            PERFORM pg_sleep(5);
        END;
    END LOOP;
    RAISE EXCEPTION 'items, sources, providers or terms stayed locked';
END $$;
