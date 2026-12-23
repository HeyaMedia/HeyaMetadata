-- Indexes. Each says what reads it. `idx_` names tell them from constraints.
-- pg_trgm is installed in `public`, which is not on the path.
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;

-- Items: by public ID, by exact name, by words, and by part of a word.
CREATE UNIQUE INDEX idx_items_uuid ON items (uuid);
CREATE INDEX idx_items_fold ON items (kind, fold(title));
CREATE INDEX idx_items_words ON items USING gin (words(title));
CREATE INDEX idx_items_part ON items USING gin (lower(title) public.gin_trgm_ops)
    WHERE kind IN ('movie','show','person','company','collection','book','artist');
CREATE INDEX idx_items_sort ON items (fold(sort_title)) WHERE sort_title IS NOT NULL AND kind = 'artist';
-- Lists of what the catalog shows, by each order. Music lists only artists.
CREATE INDEX idx_items_by_title ON items (kind, lower(title), id)
    WHERE kind IN ('movie','show','person','company','collection','book','artist');
CREATE INDEX idx_items_by_date ON items (kind, date DESC NULLS LAST, id)
    WHERE kind IN ('movie','show','collection','book');
CREATE INDEX idx_items_by_votes ON items (kind, votes DESC NULLS LAST, id)
    WHERE kind IN ('movie','show','person','book');
CREATE INDEX idx_items_overview ON items (overview_id) WHERE overview_id IS NOT NULL;
CREATE INDEX idx_items_image ON items (image_id) WHERE image_id IS NOT NULL;

-- Names in all languages.
CREATE INDEX idx_titles_item ON titles (item_id, language_id);
CREATE INDEX idx_titles_fold ON titles (fold(title));
CREATE INDEX idx_titles_words ON titles USING gin (words(title));
CREATE INDEX idx_titles_part ON titles USING gin (lower(title) public.gin_trgm_ops);

-- The other direction of each shared table.
CREATE INDEX idx_external_ids_item ON external_ids (item_id);
CREATE INDEX idx_item_genres_genre ON item_genres (genre_id, item_id);
CREATE INDEX idx_genre_names_genre ON genre_names (genre_id);
CREATE INDEX idx_genres_part ON genres USING gin (lower(name) public.gin_trgm_ops);
CREATE INDEX idx_relations_other ON relations (other_id, type);
CREATE INDEX idx_websites_url ON websites USING hash (url);

-- Movies, shows and people.
CREATE INDEX idx_shows_anime ON shows (item_id) WHERE anime;
CREATE INDEX idx_episodes_airs ON episodes (airs_at) WHERE airs_at IS NOT NULL;
CREATE INDEX idx_episode_numbers ON episode_numbers (provider, ordering, season, number);
CREATE INDEX idx_credits_person ON credits (person_id, item_id);
CREATE INDEX idx_item_companies_company ON item_companies (company_id, item_id);
CREATE INDEX idx_country_releases_item ON country_releases (item_id, country_id);
CREATE INDEX idx_watch_offers_company ON watch_offers (company_id);

-- Music.
CREATE INDEX idx_artists_latest ON artists (latest_release DESC NULLS LAST, item_id);
CREATE INDEX idx_artists_area ON artists (area_id) WHERE area_id IS NOT NULL;
CREATE INDEX idx_artists_begin_area ON artists (begin_area_id) WHERE begin_area_id IS NOT NULL;
CREATE INDEX idx_artists_end_area ON artists (end_area_id) WHERE end_area_id IS NOT NULL;
CREATE INDEX idx_labels_area ON labels (area_id) WHERE area_id IS NOT NULL;
CREATE INDEX idx_places_area ON places (area_id) WHERE area_id IS NOT NULL;
CREATE INDEX idx_credit_names_artist ON artist_credit_names (artist_id, artist_credit_id);
CREATE INDEX idx_albums_credit ON albums (artist_credit_id);
CREATE INDEX idx_releases_credit ON releases (artist_credit_id);
CREATE INDEX idx_releases_album ON releases (album_id);
CREATE INDEX idx_releases_barcode ON releases (barcode) WHERE barcode IS NOT NULL;
CREATE INDEX idx_songs_credit ON songs (artist_credit_id);
CREATE INDEX idx_songs_isrc ON songs USING gin (isrcs) WHERE isrcs IS NOT NULL;
CREATE INDEX idx_tracks_release ON tracks (release_id);
CREATE INDEX idx_tracks_song ON tracks (song_id);
CREATE INDEX idx_tracks_credit ON tracks (artist_credit_id) WHERE artist_credit_id IS NOT NULL;
CREATE INDEX idx_disc_ids_code ON disc_ids (code);
CREATE INDEX idx_release_labels_label ON release_labels (label_id);
CREATE INDEX idx_release_countries_area ON release_countries (area_id);
CREATE INDEX idx_links_from ON links (from_id);
CREATE INDEX idx_links_to ON links (to_id);

-- The service.
CREATE INDEX idx_sources_item ON sources (item_id);
CREATE INDEX idx_sources_waiting ON sources (provider, retry_at) WHERE state = 'waiting';
CREATE INDEX idx_sources_running ON sources (provider, lease_until) WHERE state = 'running';
CREATE INDEX idx_changes_item ON changes (item_uuid);
CREATE INDEX idx_lookups_open ON lookups (client_id, created_at) WHERE state = 'pending';
CREATE INDEX idx_lookups_done ON lookups (finished_at) WHERE finished_at IS NOT NULL;
CREATE INDEX idx_lookups_item ON lookups (item_id) WHERE item_id IS NOT NULL;
CREATE INDEX idx_lookup_candidates_item ON lookup_candidates (item_id);
CREATE INDEX idx_lookup_sections_source ON lookup_sections (source_id);
CREATE INDEX idx_task_runs_name ON task_runs (name, started_at DESC);
CREATE INDEX idx_match_decisions_item ON match_decisions (item_id);
CREATE INDEX idx_match_decisions_other ON match_decisions (other_id);
CREATE INDEX idx_album_decisions_artist ON album_decisions (artist_id, release_id, id DESC);
CREATE INDEX idx_album_decisions_release ON album_decisions (release_id);
CREATE INDEX idx_album_decisions_album ON album_decisions (album_id) WHERE album_id IS NOT NULL;
CREATE INDEX idx_match_decisions_client ON match_decisions (client_id) WHERE client_id IS NOT NULL;
