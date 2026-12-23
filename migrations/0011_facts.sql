-- What each provider answer says, as typed rows. One source is one row of
-- source_record or imported_source. Its key is `source` in every table here.
-- Columns are ordered by alignment: 8 bytes, 4, 2, 1, then variable length.
CREATE SEQUENCE source_key AS integer;
ALTER TABLE source_record ADD COLUMN source_key integer NOT NULL DEFAULT nextval('source_key');
ALTER TABLE imported_source ADD COLUMN source_key integer NOT NULL DEFAULT nextval('source_key');
CREATE UNIQUE INDEX source_record_key ON source_record(source_key);
CREATE UNIQUE INDEX imported_source_key ON imported_source(source_key);

-- A row means that the facts of this source are saved.
CREATE TABLE fact (
    source integer PRIMARY KEY,
    detail smallint,
    watch boolean NOT NULL,
    digest bytea NOT NULL
);

CREATE FUNCTION drop_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM fact WHERE source=OLD.source_key;
    RETURN NULL;
END $$;
CREATE TRIGGER drop_facts AFTER DELETE ON source_record
    FOR EACH ROW EXECUTE FUNCTION drop_facts();
CREATE TRIGGER drop_facts AFTER DELETE ON imported_source
    FOR EACH ROW EXECUTE FUNCTION drop_facts();

-- Repeated text, each value once and exactly as a source wrote it.
CREATE TABLE keyword (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE job (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE company (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE language (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE country (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE watch_provider (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE image_category (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE word (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);

-- Each genre once, with every spelling that a source uses for it. Facts point
-- to the spelling, so that they read back as written. Spellings that differ
-- only in case belong to one genre.
CREATE TABLE genre (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL);
CREATE UNIQUE INDEX genre_folded ON genre (lower(name));
CREATE TABLE genre_name (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    genre integer NOT NULL REFERENCES genre,
    name text NOT NULL UNIQUE
);
CREATE INDEX genre_spellings ON genre_name (genre);
CREATE INDEX genre_name_folded ON genre_name (lower(name));

-- The names of TMDB, TVDB and TVmaze that mean the same. TMDB's combined
-- television genres, such as Sci-Fi & Fantasy, stay their own.
WITH spelled(genre, name) AS (VALUES
    ('Science Fiction','Science Fiction'), ('Science Fiction','Sci-Fi'), ('Science Fiction','Science-Fiction'),
    ('Children','Children'), ('Children','Kids'),
    ('Sport','Sport'), ('Sport','Sports'),
    ('Talk Show','Talk Show'), ('Talk Show','Talk'), ('Talk Show','Talk-Show'),
    ('Game Show','Game Show'), ('Game Show','Game-Show'),
    ('Reality','Reality'), ('Reality','Reality-TV'),
    ('Soap','Soap'), ('Soap','Soap Opera'),
    ('Mini-Series','Mini-Series'), ('Mini-Series','Miniseries'),
    ('Home and Garden','Home and Garden'), ('Home and Garden','Home & Garden')
), added AS (
    INSERT INTO genre(name) SELECT DISTINCT genre FROM spelled RETURNING id, name
)
INSERT INTO genre_name(genre, name) SELECT added.id, spelled.name FROM spelled JOIN added ON added.name=spelled.genre;

-- One row for each outside person, title, release, company or video that a link
-- points to, with what the first link said about it. A link stores such a value
-- only when it says something else: NULL means as here, and '' means that the
-- link has none although this row has one.
CREATE TABLE reference (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind integer NOT NULL,
    scheme integer NOT NULL,
    value text NOT NULL,
    name text,
    image text,
    image_thumbnail text,
    date text,
    overview text COMPRESSION lz4,
    UNIQUE (kind, scheme, value)
);

-- What the source calls the title.
CREATE TABLE source_id (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    scheme integer NOT NULL,
    value text NOT NULL,
    PRIMARY KEY (source, scheme)
);
-- kind: 0 main, 1 original, 2 alias, 3 by language, 4 the release date of the title.
CREATE TABLE title (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    language integer,
    kind smallint NOT NULL,
    value text NOT NULL,
    PRIMARY KEY (source, kind, position)
);
CREATE TABLE description (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    language integer NOT NULL,
    body text COMPRESSION lz4 NOT NULL,
    PRIMARY KEY (source, language)
);

-- What describes it.
CREATE TABLE entity_genre (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    genre_name integer NOT NULL,
    PRIMARY KEY (source, position)
);
CREATE TABLE entity_keyword (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    keyword integer NOT NULL,
    PRIMARY KEY (source, position)
);
CREATE TABLE metric (
    value bigint NOT NULL,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    name integer NOT NULL,
    PRIMARY KEY (source, name)
);
CREATE TABLE rating (
    votes bigint,
    value double precision NOT NULL,
    scale double precision NOT NULL,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    provider integer NOT NULL,
    system integer NOT NULL,
    PRIMARY KEY (source, position)
);
-- slot 0 holds the images of the title, slot 1 the covers of an artist's albums.
-- image_id is empty when it is the SHA-256 of source, category and path.
CREATE TABLE artwork (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    image_source integer NOT NULL,
    category integer NOT NULL,
    language integer,
    width integer,
    height integer,
    likes integer,
    slot smallint NOT NULL,
    cover text,
    image_id text,
    path text NOT NULL,
    thumbnail text,
    PRIMARY KEY (source, slot, position)
);
CREATE TABLE lyrics (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    instrumental boolean NOT NULL,
    id text NOT NULL,
    plain_sha256 text,
    synced_sha256 text
);
CREATE TABLE certification (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    country integer NOT NULL,
    certification text NOT NULL,
    PRIMARY KEY (source, country)
);
CREATE TABLE release_event (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    position integer NOT NULL,
    country integer NOT NULL,
    format integer,
    date text,
    certification text,
    PRIMARY KEY (source, position)
);
CREATE TABLE watch_service (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    provider integer NOT NULL,
    provider_key text NOT NULL,
    logo_path text,
    title_url text,
    PRIMARY KEY (source, provider_key)
);
CREATE TABLE watch_region (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    country integer NOT NULL,
    url text NOT NULL,
    PRIMARY KEY (source, country)
);
CREATE TABLE watch_offer (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    country integer NOT NULL,
    offer integer NOT NULL,
    providers text[] NOT NULL,
    PRIMARY KEY (source, country, offer)
);

-- What the title is.
CREATE TABLE movie (
    budget bigint,
    revenue bigint,
    popularity double precision,
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    runtime integer,
    original_language integer,
    status integer,
    adult boolean,
    animation boolean,
    countries integer[] NOT NULL,
    languages integer[] NOT NULL,
    tagline text,
    homepage text
);
CREATE TABLE series (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    seasons integer,
    episodes integer,
    original_language integer,
    status integer,
    format integer,
    in_production boolean,
    runtimes integer[] NOT NULL,
    languages integer[] NOT NULL,
    countries integer[] NOT NULL,
    last_air_date text,
    next_air_date text,
    homepage text
);
CREATE TABLE broadcast (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    network integer,
    web_channel integer,
    country integer,
    timezone integer,
    days text[] NOT NULL,
    air_time text,
    official_site text,
    source_url text NOT NULL
);
CREATE TABLE scheduled_episode (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    season integer,
    number integer,
    slot smallint NOT NULL,
    title text,
    date text,
    airstamp text,
    PRIMARY KEY (source, slot)
);
CREATE TABLE season (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    number integer NOT NULL,
    episode_count integer,
    series_id text NOT NULL,
    anidb_entry text
);
CREATE TABLE episode (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    season integer NOT NULL,
    episode integer NOT NULL,
    runtime integer,
    category integer,
    series_id text NOT NULL,
    production_code text
);
CREATE TABLE person (
    popularity double precision,
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    gender integer,
    department integer,
    birth_place text,
    died text,
    homepage text
);
CREATE TABLE book (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    language integer,
    publisher integer,
    format smallint NOT NULL,
    openlibrary_work text,
    published text,
    edition text,
    authors text[] NOT NULL,
    narrators text[] NOT NULL
);
CREATE TABLE music_release (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    country integer,
    barcode text
);
CREATE TABLE music_recording (
    duration_ms bigint,
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    isrcs text[] NOT NULL
);
CREATE TABLE music_work (
    source integer PRIMARY KEY REFERENCES fact ON DELETE CASCADE,
    category integer
);

-- How titles connect. Each table holds one kind of connection. `ordinal` is the
-- place of a link among all links of its source. A target is a `reference`
-- row, and name, image, date and overview are as described there.
-- cast and guest_stars.
CREATE TABLE cast_credit (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    person integer,
    position integer,
    guest boolean NOT NULL,
    character text,
    name text,
    image text,
    PRIMARY KEY (source, ordinal)
);
-- crew and creator.
CREATE TABLE crew_credit (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    person integer,
    job integer,
    creator boolean NOT NULL,
    name text,
    image text,
    PRIMARY KEY (source, ordinal)
);
-- filmography and known_for: the titles on a person's record.
CREATE TABLE filmography (
    score double precision,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    title integer,
    job integer,
    position integer,
    known_for boolean NOT NULL,
    character text,
    name text,
    image text,
    date text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
-- studio and network. The name is the company.
CREATE TABLE entity_company (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    company integer NOT NULL,
    target integer,
    network boolean NOT NULL,
    PRIMARY KEY (source, ordinal)
);
CREATE TABLE season_list (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    season integer,
    number integer,
    name text,
    image text,
    date text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
CREATE TABLE episode_list (
    duration_ms bigint,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    episode integer,
    number integer,
    category integer,
    name text,
    image text,
    date text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
-- Numbering of an episode by TVDB, TheXEM or a reviewed order.
CREATE TABLE episode_placement (
    duration_ms bigint,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    episode integer,
    name text,
    image text,
    date text,
    PRIMARY KEY (source, ordinal)
);
-- Episode names and descriptions in another language.
CREATE TABLE translation (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    episode integer,
    name text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
CREATE TABLE video (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    video integer,
    category integer,
    name text,
    PRIMARY KEY (source, ordinal)
);
-- similar and recommendation.
CREATE TABLE similar_title (
    score double precision,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    title integer,
    position integer,
    recommended boolean NOT NULL,
    name text,
    image text,
    date text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
-- store_release, and the release that a song is on (song_album).
CREATE TABLE store_release (
    duration_ms bigint,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    release integer,
    category integer,
    position integer,
    medium integer,
    song_album boolean NOT NULL,
    artist text,
    name text,
    image text,
    date text,
    PRIMARY KEY (source, ordinal)
);
-- store_track and top_track.
CREATE TABLE store_track (
    duration_ms bigint,
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    recording integer,
    category integer,
    position integer,
    medium integer,
    top boolean NOT NULL,
    artist text,
    name text,
    image text,
    date text,
    PRIMARY KEY (source, ordinal)
);
-- Members of a collection or of a band.
CREATE TABLE member (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    member integer,
    position integer,
    name text,
    image text,
    date text,
    overview text COMPRESSION lz4,
    PRIMARY KEY (source, ordinal)
);
-- The collection that a film belongs to.
CREATE TABLE collection (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    collection integer,
    name text,
    image text,
    PRIMARY KEY (source, ordinal)
);
-- kind: 0 related_anime, 1 franchise, 2 cour, 3 entry_title.
CREATE TABLE anime_relation (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    entry integer,
    role integer,
    kind smallint NOT NULL,
    name text,
    image text,
    image_thumbnail text,
    date text,
    PRIMARY KEY (source, ordinal)
);
-- artist_credit, and the composer of a work (composer).
CREATE TABLE artist_credit (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    artist integer,
    role integer,
    composer boolean NOT NULL,
    name text,
    PRIMARY KEY (source, ordinal)
);
-- Addresses, such as a Wikipedia page.
CREATE TABLE link (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    site integer,
    url text NOT NULL,
    PRIMARY KEY (source, ordinal)
);

-- The parts of a link that repeat.
CREATE TABLE link_title (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    language integer NOT NULL,
    title text NOT NULL,
    PRIMARY KEY (source, ordinal, language)
);
CREATE TABLE link_external_id (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    scheme integer NOT NULL,
    value text NOT NULL,
    PRIMARY KEY (source, ordinal, scheme)
);
-- The number of an episode in other orders: DVD, absolute, AniDB, TheXEM.
CREATE TABLE episode_number (
    source integer NOT NULL REFERENCES fact ON DELETE CASCADE,
    ordinal integer NOT NULL,
    position integer NOT NULL,
    scheme integer NOT NULL,
    season integer NOT NULL,
    episode text NOT NULL,
    absolute text,
    PRIMARY KEY (source, ordinal, position)
);

-- The titles of a person, and the titles of a company or genre.
CREATE INDEX cast_person ON cast_credit(person) WHERE person IS NOT NULL;
CREATE INDEX crew_person ON crew_credit(person) WHERE person IS NOT NULL;
CREATE INDEX company_titles ON entity_company(company);
CREATE INDEX genre_titles ON entity_genre(genre_name);

-- What each provider sent, as gzip bytes. No query looks inside.
-- The checksum is the SHA-256 of the bytes before compression.
CREATE TABLE provider_answer (
    received timestamptz NOT NULL DEFAULT now(),
    provider text NOT NULL,
    kind text NOT NULL,
    external text NOT NULL,
    language text NOT NULL,
    checksum bytea NOT NULL CHECK (octet_length(checksum)=32),
    body bytea STORAGE EXTERNAL NOT NULL,
    PRIMARY KEY (provider, kind, external, language)
);
