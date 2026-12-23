-- MusicBrainz as typed tables, loaded by `musicbrainz load-postgres`. Every
-- record has a short number and other tables use it instead of the 16-byte ID.
-- Only what the load needs is indexed here. The rest is in
-- src/musicbrainz/indexes.sql, which the loader runs afterwards.
--
-- Columns are ordered widest first to avoid padding. An empty text is NULL
-- unless a comment says otherwise.
--
-- Not stored, because they are derived:
--   description = first of disambiguation, type, primary type, country
--   search_text = lower(title, sort_name and alias names, joined by newlines)
--   credit_key  = name_key(printed names and joining texts, in order)
CREATE SCHEMA mb;

-- Records, and addresses, share one number space, so that either end of a
-- relationship is a single integer.
CREATE SEQUENCE mb.node AS integer;

CREATE TABLE mb.kind (id smallint PRIMARY KEY, name text NOT NULL);
INSERT INTO mb.kind (id, name) VALUES
    (0,''), (1,'area'), (2,'artist'), (3,'event'), (4,'instrument'), (5,'label'),
    (6,'place'), (7,'recording'), (8,'release'), (9,'release-group'),
    (10,'series'), (11,'work'), (12,'url'), (13,'genre'), (14,'mood');

-- Repeated text: types, genders, statuses, packaging, formats, countries,
-- languages, scripts, qualities, locales and attributes. `family` says which.
CREATE TABLE mb.term (
    id smallint PRIMARY KEY,
    family smallint NOT NULL,
    mbid uuid,
    name text NOT NULL
);

-- One row per record of any kind. A row without a sequence is only referred
-- to: MusicBrainz named it, but we have no document for it.
CREATE TABLE mb.item (
    id integer PRIMARY KEY DEFAULT nextval('mb.node'),
    sequence integer,
    credit integer,
    raw_bytes integer,
    votes integer,
    rating real,
    kind smallint NOT NULL,
    type smallint,
    country smallint,
    mbid uuid NOT NULL,
    title text NOT NULL,
    sort_name text,
    disambiguation text COMPRESSION lz4,
    -- Stored, unlike the design: the name is folded after featured artists are
    -- cut off, keeping Unicode Alphabetic and Numeric characters. SQL has no
    -- expression that agrees with Rust on either.
    name_key text
);
-- The load finds records and their references by this.
CREATE UNIQUE INDEX item_mbid ON mb.item (mbid, kind);

CREATE TABLE mb.url (
    id integer PRIMARY KEY DEFAULT nextval('mb.node'),
    mbid uuid NOT NULL,
    address text COMPRESSION lz4 NOT NULL
);
CREATE UNIQUE INDEX url_mbid ON mb.url (mbid);

-- Annotations.
CREATE TABLE mb.note (
    item integer PRIMARY KEY,
    text text COMPRESSION lz4 NOT NULL
);

-- In the tables of a kind, `area_name` and its like are NULL when the printed
-- name equals the title of the area, and '' when none was printed.
CREATE TABLE mb.artist (
    id integer PRIMARY KEY,
    area integer,
    begin_area integer,
    end_area integer,
    gender smallint,
    ended boolean NOT NULL,
    begin_date text,
    end_date text,
    area_name text,
    begin_area_name text,
    end_area_name text,
    ipis text[],
    isnis text[]
);
CREATE TABLE mb.label (
    id integer PRIMARY KEY,
    area integer,
    label_code integer,
    ended boolean NOT NULL,
    begin_date text,
    end_date text,
    area_name text,
    ipis text[],
    isnis text[]
);
CREATE TABLE mb.area (
    id integer PRIMARY KEY,
    ended boolean NOT NULL,
    begin_date text,
    end_date text,
    iso1 text[],
    iso2 text[],
    iso3 text[]
);
CREATE TABLE mb.place (
    latitude double precision,
    longitude double precision,
    id integer PRIMARY KEY,
    area integer,
    ended boolean NOT NULL,
    begin_date text,
    end_date text,
    area_name text,
    address text
);
CREATE TABLE mb.event (
    id integer PRIMARY KEY,
    ended boolean NOT NULL,
    cancelled boolean NOT NULL,
    begin_date text,
    end_date text,
    start_time text,
    setlist text COMPRESSION lz4
);
CREATE TABLE mb.instrument (
    id integer PRIMARY KEY,
    description text COMPRESSION lz4 NOT NULL
);
CREATE TABLE mb.work (
    id integer PRIMARY KEY,
    language smallint,
    languages smallint[],
    iswcs text[]
);
CREATE TABLE mb.work_attribute (
    work integer,
    ord smallint,
    type smallint,
    value_id uuid,
    value text,
    PRIMARY KEY (work, ord)
);
CREATE TABLE mb.recording (
    id integer PRIMARY KEY,
    length integer,
    video boolean NOT NULL,
    date text,
    isrcs text[]
);
CREATE TABLE mb.release_group (
    id integer PRIMARY KEY,
    primary_type smallint,
    secondary_types smallint[],
    date text
);
CREATE TABLE mb.release (
    id integer PRIMARY KEY,
    album_group integer,
    cover_count integer NOT NULL,
    status smallint,
    packaging smallint,
    quality smallint,
    language smallint,
    script smallint,
    cover_artwork boolean NOT NULL,
    cover_front boolean NOT NULL,
    cover_back boolean NOT NULL,
    cover_darkened boolean NOT NULL,
    date text,
    barcode text, -- NULL and '' differ: unknown, or known to have none
    asin text
);
CREATE TABLE mb.release_event (
    release integer,
    area integer,
    ord smallint,
    date text,
    area_name text,
    PRIMARY KEY (release, ord)
);
CREATE TABLE mb.release_label (
    release integer,
    label integer,
    ord smallint,
    label_name text,
    catalog_number text,
    PRIMARY KEY (release, ord)
);
CREATE TABLE mb.medium (
    release integer,
    position integer NOT NULL,
    track_count integer NOT NULL,
    track_offset integer,
    ord smallint,
    format smallint,
    mbid uuid,
    title text,
    PRIMARY KEY (release, ord)
);
CREATE TABLE mb.disc (
    release integer,
    medium_position integer NOT NULL,
    sectors integer NOT NULL,
    ord smallint,
    disc_id text NOT NULL,
    offsets integer[],
    PRIMARY KEY (release, ord)
);

CREATE TABLE mb.alias (
    item integer,
    ord smallint,
    kind smallint NOT NULL, -- of the item, for partial indexes
    locale smallint,
    type smallint,
    is_primary boolean,
    ended boolean NOT NULL,
    name text NOT NULL,
    sort_name text, -- NULL when it equals the name, '' when there is none
    begin_date text,
    end_date text,
    PRIMARY KEY (item, ord)
);

CREATE TABLE mb.genre (
    id integer PRIMARY KEY,
    mbid uuid, -- NULL for tags
    name text NOT NULL,
    note text
);
CREATE TABLE mb.item_genre (
    item integer,
    genre integer NOT NULL,
    votes integer NOT NULL,
    ord smallint,
    is_tag boolean,
    PRIMARY KEY (item, is_tag, ord)
);

CREATE TABLE mb.credit (id integer PRIMARY KEY);
CREATE TABLE mb.credit_artist (
    credit integer,
    artist integer NOT NULL,
    position smallint,
    name text NOT NULL,
    join_phrase text,
    PRIMARY KEY (credit, position)
);

-- Title, number, length and credit are NULL when they equal the recording's
-- (the number: the position). '' , -1 and 0 then mean that there is none. An
-- update of a recording must write these out first, or its tracks change too.
CREATE TABLE mb.track (
    release integer,
    recording integer NOT NULL,
    medium integer NOT NULL,
    position integer NOT NULL,
    length integer,
    credit integer,
    ord smallint,
    part smallint NOT NULL, -- 0 pregap, 1 track, 2 data track
    mbid uuid NOT NULL,
    number text,
    title text,
    PRIMARY KEY (release, ord)
);

CREATE TABLE mb.link_type (
    id smallint PRIMARY KEY,
    kind0 smallint NOT NULL,
    kind1 smallint NOT NULL,
    mbid uuid,
    name text NOT NULL
);
-- `a` is the first entity of the relationship and `b` the second, whose kinds
-- the type gives. `ord_a` is its place in the list of `a`, and NULL when the
-- document of `a` does not list it.
CREATE TABLE mb.link (
    id integer PRIMARY KEY,
    a integer NOT NULL,
    b integer NOT NULL,
    ord_a integer,
    ord_b integer,
    type smallint NOT NULL
);
-- `name_a` and `name_b` are the printed names of the ends where they differ
-- from their titles. `credit_a` and `credit_b` are the credited names.
CREATE TABLE mb.link_detail (
    link integer PRIMARY KEY,
    ordering_key integer,
    ended boolean NOT NULL,
    begin_date text,
    end_date text,
    attributes smallint[],
    value_names smallint[],
    value_texts text[],
    credit_names smallint[],
    credit_texts text[],
    credit_a text,
    credit_b text,
    name_a text,
    name_b text
);

-- The hourly updates that are in. `missing` names the types a feed omitted.
CREATE TABLE mb.update (
    sequence integer PRIMARY KEY,
    applied_at timestamptz NOT NULL DEFAULT now(),
    snapshot boolean NOT NULL,
    kinds text[],
    missing text[]
);
