-- Which page of a shop lists an album, to judge a page by all its albums. The
-- title, year and barcode are on the release.
CREATE TABLE shop_albums (
    provider text NOT NULL CHECK (provider IN ('deezer', 'apple')),
    album text NOT NULL CHECK (length(album) BETWEEN 1 AND 32),
    page text NOT NULL CHECK (length(page) BETWEEN 1 AND 32),
    release_id integer NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    tracks integer CHECK (tracks > 0),
    PRIMARY KEY (provider, album)
);
CREATE INDEX shop_albums_page ON shop_albums (provider, page);
CREATE INDEX shop_albums_release ON shop_albums (release_id);

-- Which artist a shop's artist page belongs to, proven once per page. A row
-- with basis 'not' says that the page is not this artist.
CREATE TABLE shop_pages (
    provider text NOT NULL CHECK (provider IN ('deezer', 'apple')),
    page text NOT NULL CHECK (length(page) BETWEEN 1 AND 32),
    artist_id integer NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    basis text NOT NULL CHECK (basis IN ('link', 'code', 'title', 'not')),
    checked_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, page, artist_id)
);
-- A page is at most one artist.
CREATE UNIQUE INDEX shop_pages_owner ON shop_pages (provider, page) WHERE basis <> 'not';
CREATE INDEX shop_pages_artist ON shop_pages (artist_id);

-- Where the fill of shop_albums from the kept answers is.
CREATE TABLE shop_fill (after_source integer NOT NULL);
INSERT INTO shop_fill VALUES (0);
