-- Pages of one kind in the order of the public ID.
CREATE INDEX idx_items_kind_uuid ON items (kind, uuid);
-- Recent and failed answers, for the activity page and the refresh.
CREATE INDEX idx_sources_checked ON sources (checked_at DESC) WHERE checked_at IS NOT NULL;
CREATE INDEX idx_sources_failed ON sources (provider) WHERE state = 'failed';
INSERT INTO providers (provider, interval_ms, slots) VALUES
    ('listenbrainz',1100,1), ('trakt',1100,1) ON CONFLICT DO NOTHING;
