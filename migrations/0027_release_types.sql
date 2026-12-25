-- A store says whether its release is an album, a single or an EP. A release
-- without a release group had nowhere to keep that.
ALTER TABLE releases ADD COLUMN type_id smallint REFERENCES terms;
COMMENT ON COLUMN releases.type_id IS 'Album, Single or EP as the store says it; the same terms as albums.type_id. NULL: not known.';
