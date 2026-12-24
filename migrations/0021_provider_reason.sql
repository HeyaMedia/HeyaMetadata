-- Why a provider is not asked now, and since when. They count only while it
-- is paused or its next start lies ahead.
ALTER TABLE providers
    ADD COLUMN reason text,
    ADD COLUMN reason_since timestamptz;
