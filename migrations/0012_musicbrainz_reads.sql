-- What reading MusicBrainz from the `mb` tables needs beyond 0010 and the
-- loader's indexes. Apply it after the load: it indexes loaded tables.

-- A name as it is compared: compatibility forms folded, lower case, letters
-- and digits only. The same as `name_key` for nearly every name.
CREATE FUNCTION mb.fold(value text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN regexp_replace(lower(normalize(value, NFKC) COLLATE "pg_c_utf8"), '[^[:alnum:]]+', '', 'g');

-- search.rs find, exact alias names.
CREATE INDEX alias_name_fold ON mb.alias (kind, mb.fold(name));
-- search.rs find, exact sort names of artists such as "Beatles, The".
CREATE INDEX item_sort_fold ON mb.item (mb.fold(sort_name)) WHERE kind = 2 AND sort_name IS NOT NULL;
-- search.rs directory, pages of one kind in ID order.
CREATE INDEX item_kind_mbid ON mb.item (kind, mbid) WHERE sequence IS NOT NULL;
-- find.rs songs, recordings by ISRC.
CREATE INDEX recording_isrc ON mb.recording USING gin (isrcs);

-- Every artist with the date of its latest release, for release-date paging.
-- `name` is the lower-case title, in byte order like the catalogue's.
CREATE TABLE mb.artist_rank (
    artist integer PRIMARY KEY,
    cover_group integer,
    mbid uuid NOT NULL,
    latest text COLLATE "C" NOT NULL, -- '' when nothing is dated
    name text COLLATE "C" NOT NULL
);
-- search/rank.rs latest, dates of chosen artists.
CREATE INDEX artist_rank_mbid ON mb.artist_rank (mbid);
-- search/rank.rs ranked, newest, oldest and by name.
CREATE INDEX artist_rank_newest ON mb.artist_rank (latest, mbid);
CREATE INDEX artist_rank_oldest ON mb.artist_rank ((latest = ''), latest, mbid);
CREATE INDEX artist_rank_name ON mb.artist_rank (name, mbid);
-- One row: how many artists are ranked, and when they were.
CREATE TABLE mb.artist_rank_state (
    built timestamptz NOT NULL,
    total integer NOT NULL
);

-- Records that an hourly update changed, for the change feed to take.
CREATE TABLE mb.changed (
    kind smallint,
    mbid uuid,
    sequence integer NOT NULL,
    PRIMARY KEY (kind, mbid)
);

-- A hash of what is held of each record, from its document. A full export is
-- compared with these. Records from the load have none until the first one.
CREATE TABLE mb.item_hash (
    item integer PRIMARY KEY,
    hash bigint NOT NULL
);

-- A distinct artist credit is found again by what it says. `musicbrainz sync`
-- fills this from mb.credit_artist and keeps it up to date.
CREATE TABLE mb.credit_hash (
    credit integer PRIMARY KEY,
    hash bytea NOT NULL
);
-- update.rs, the credits of a packet that we already have.
CREATE INDEX credit_hash_hash ON mb.credit_hash (hash);
