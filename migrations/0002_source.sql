-- A movie may have a legacy API response alongside its normalized facts.
-- Both ClickHouse objects use the same immutable observation ID.
ALTER TABLE source_record ADD COLUMN movie_sha bytea,
    ADD CHECK (movie_sha IS NULL OR
        (archive_id IS NOT NULL AND facts IS NOT NULL AND octet_length(movie_sha)=32));

ALTER TABLE imported_source ADD COLUMN archive_id uuid UNIQUE,
    ADD COLUMN archive_sha bytea,
    ADD CHECK ((archive_id IS NULL) = (archive_sha IS NULL)),
    ADD CHECK (octet_length(archive_sha)=32);

ALTER TABLE anidb_title_sync ADD COLUMN archive_id uuid,
    ADD COLUMN archive_sha bytea,
    ADD CHECK ((archive_id IS NULL) = (archive_sha IS NULL)),
    ADD CHECK (octet_length(archive_sha)=32);

-- The scheduler, watch freshness check and MusicBrainz identity match use
-- these three values. A non-null marker also signals an existing response.
CREATE FUNCTION source_marker(f jsonb)
RETURNS jsonb LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT jsonb_strip_nulls(jsonb_build_object(
        'date', f->'date',
        'watch', CASE WHEN f ? 'watch' THEN '{}'::jsonb END,
        'ids', CASE WHEN f#>>'{ids,musicbrainz}' IS NOT NULL THEN
            jsonb_build_object('musicbrainz', f#>>'{ids,musicbrainz}') END))
$$;

-- Keep only the IDs and scope used to resolve recommendation targets.
CREATE FUNCTION import_marker(f jsonb, origin text)
RETURNS jsonb LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT CASE WHEN origin='anime_lists' THEN jsonb_build_object('links',coalesce((
        SELECT jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
            'relation','cour', 'role',l->'role',
            'external_ids',jsonb_build_object('anilist', l#>'{external_ids,anilist}', 'mal', l#>'{external_ids,mal}'),
            'placements',jsonb_build_array(jsonb_build_object('season',l#>'{placements,0,season}')))))
        FROM jsonb_array_elements(f->'links') l
        WHERE l->>'relation'='cour' AND (l->'external_ids') ?| ARRAY['anilist','mal']
        AND coalesce(l->>'role','TV') IN ('TV','ONA') AND l#>'{placements,0,season}' > '0'::jsonb
    ),'[]'::jsonb)) ELSE '{}'::jsonb END
$$;
