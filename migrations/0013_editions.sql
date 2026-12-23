-- One small typed row for each record and language, beside the revision. It
-- holds what orders and filters a list, decided by the priority rules, and
-- pointers into the typed tables. Text, images and links are read from those
-- tables and from `mb`.
ALTER TABLE projection
    ALTER COLUMN body DROP NOT NULL,
    ALTER COLUMN links DROP NOT NULL,
    ADD COLUMN kind text,
    ADD COLUMN title text,
    ADD COLUMN date text,
    ADD COLUMN latest_release text,
    ADD COLUMN visible boolean NOT NULL DEFAULT true,
    -- The edition that browsing shows: en-US, else und, else the first.
    ADD COLUMN main boolean NOT NULL DEFAULT false,
    ADD COLUMN mbid uuid,
    ADD COLUMN keys text[] NOT NULL DEFAULT '{}',
    ADD COLUMN providers text[] NOT NULL DEFAULT '{}',
    ADD COLUMN genre_keys text[] NOT NULL DEFAULT '{}',
    ADD COLUMN votes bigint NOT NULL DEFAULT 0,
    ADD COLUMN has_cover boolean NOT NULL DEFAULT false,
    ADD COLUMN summary text,
    ADD COLUMN popularity double precision,
    ADD COLUMN rating_source text,
    ADD COLUMN rating_system text,
    ADD COLUMN rating_value double precision,
    ADD COLUMN rating_scale double precision,
    -- The `description` row that the edition shows.
    ADD COLUMN overview_source integer,
    ADD COLUMN overview_language integer;

-- search/served_page.rs, pages of the catalogue by each order.
CREATE INDEX projection_votes ON projection (kind, votes DESC, lower(title)) WHERE main AND visible;
CREATE INDEX projection_date ON projection (kind, (nullif(date,'')) DESC NULLS LAST, lower(title))
    WHERE main AND visible;
CREATE INDEX projection_title ON projection (kind, lower(title)) WHERE main AND visible;
CREATE INDEX projection_genres ON projection USING gin (genre_keys) WHERE main AND visible;
CREATE INDEX projection_keys ON projection USING gin (keys) WHERE visible;
CREATE INDEX projection_mbid ON projection (mbid) WHERE mbid IS NOT NULL;
-- home.rs, posters of well-known titles.
CREATE INDEX projection_covers ON projection (votes DESC) WHERE main AND visible AND has_cover;

-- companies.rs, the titles of a studio or network, and the search by name.
CREATE INDEX company_target ON entity_company (target) WHERE target IS NOT NULL;
CREATE INDEX company_name_trigram ON company USING gin (lower(name) gin_trgm_ops);
-- search/served_page.rs, people and collections by name.
CREATE INDEX reference_name_trigram ON reference USING gin (lower(name) gin_trgm_ops);
CREATE INDEX collection_titles ON collection (collection) WHERE collection IS NOT NULL;

-- How many titles credit each person and collection. Counting every credit for
-- one page of people takes far longer than the page may.
CREATE TABLE credited (
    reference integer PRIMARY KEY,
    titles integer NOT NULL,
    acting boolean NOT NULL
);
CREATE INDEX credited_titles ON credited (titles DESC, reference);
-- References whose count is out of date. Appended to, never updated.
CREATE TABLE credit_dirty (reference integer NOT NULL);

CREATE FUNCTION mark_credits() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format(
        'INSERT INTO credit_dirty SELECT DISTINCT %1$I FROM changed WHERE %1$I IS NOT NULL',
        TG_ARGV[0]);
    RETURN NULL;
END $$;
CREATE TRIGGER cast_added AFTER INSERT ON cast_credit REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('person');
CREATE TRIGGER cast_removed AFTER DELETE ON cast_credit REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('person');
CREATE TRIGGER crew_added AFTER INSERT ON crew_credit REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('person');
CREATE TRIGGER crew_removed AFTER DELETE ON crew_credit REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('person');
CREATE TRIGGER collection_added AFTER INSERT ON collection REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('collection');
CREATE TRIGGER collection_removed AFTER DELETE ON collection REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION mark_credits('collection');
-- The credits saved before these triggers.
INSERT INTO credit_dirty
    SELECT person FROM cast_credit WHERE person IS NOT NULL
    UNION SELECT person FROM crew_credit WHERE person IS NOT NULL
    UNION SELECT collection FROM collection WHERE collection IS NOT NULL;

-- A MusicBrainz record is read from `mb`, so its source row holds no document.
DO $$
DECLARE found record;
BEGIN
    FOR found IN
        SELECT conname FROM pg_constraint
        WHERE conrelid='source_record'::regclass AND contype='c'
          AND (pg_get_constraintdef(oid) LIKE '%(revision = 0)%'
            OR pg_get_constraintdef(oid) LIKE '%ready%document IS NOT NULL%')
    LOOP
        EXECUTE format('ALTER TABLE source_record DROP CONSTRAINT %I', found.conname);
    END LOOP;
END $$;
ALTER TABLE source_record
    ADD CONSTRAINT source_answered CHECK (provider='musicbrainz' OR (document IS NULL) = (revision = 0)),
    ADD CONSTRAINT source_ready CHECK (provider='musicbrainz' OR state <> 'ready' OR document IS NOT NULL);
