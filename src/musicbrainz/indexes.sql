-- Run by `musicbrainz load-postgres` after the load, one statement at a time.
-- Each ends with a semicolon, and no comment contains one.

CREATE UNIQUE INDEX term_name ON mb.term (family, name, mbid) NULLS NOT DISTINCT;
CREATE UNIQUE INDEX genre_name ON mb.genre (name, mbid, note) NULLS NOT DISTINCT;
CREATE UNIQUE INDEX link_type_name ON mb.link_type (mbid, name, kind0, kind1) NULLS NOT DISTINCT;

-- Exact names, per kind.
CREATE INDEX item_name ON mb.item (kind, name_key) WHERE sequence IS NOT NULL;
-- Partial names of artists, release groups and works.
CREATE INDEX item_title_trigram ON mb.item USING gin (lower(title) gin_trgm_ops)
    WHERE kind IN (2, 9, 11) AND sequence IS NOT NULL;
CREATE INDEX alias_name_trigram ON mb.alias USING gin (lower(name) gin_trgm_ops)
    WHERE kind IN (2, 9, 11);

-- Discographies and editions.
CREATE INDEX item_credit ON mb.item (credit) WHERE credit IS NOT NULL;
CREATE INDEX credit_artist_artist ON mb.credit_artist (artist);
CREATE INDEX release_album_group ON mb.release (album_group);

-- The primary key of mb.track is the release with the place on it.
CREATE INDEX track_recording ON mb.track (recording);
CREATE INDEX link_a ON mb.link (a);
CREATE INDEX link_b ON mb.link (b);

ALTER TABLE mb.item ADD CONSTRAINT item_credit_fk FOREIGN KEY (credit) REFERENCES mb.credit;
ALTER TABLE mb.alias ADD CONSTRAINT alias_item_fk FOREIGN KEY (item) REFERENCES mb.item;
ALTER TABLE mb.credit_artist ADD CONSTRAINT credit_artist_fk FOREIGN KEY (artist) REFERENCES mb.item;
ALTER TABLE mb.release ADD CONSTRAINT release_group_fk FOREIGN KEY (album_group) REFERENCES mb.item;
ALTER TABLE mb.medium ADD CONSTRAINT medium_release_fk FOREIGN KEY (release) REFERENCES mb.release;
ALTER TABLE mb.track ADD CONSTRAINT track_release_fk FOREIGN KEY (release) REFERENCES mb.release;
ALTER TABLE mb.track ADD CONSTRAINT track_recording_fk FOREIGN KEY (recording) REFERENCES mb.item;
ALTER TABLE mb.link ADD CONSTRAINT link_type_fk FOREIGN KEY (type) REFERENCES mb.link_type;
ALTER TABLE mb.link_detail ADD CONSTRAINT link_detail_fk FOREIGN KEY (link) REFERENCES mb.link;
