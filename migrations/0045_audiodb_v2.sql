-- TheAudioDB is asked through the second version of its API, with a paid key.
-- That key allows a faster pace, and kept answers of the first version have
-- another form, so they are asked for once more.
SET LOCAL lock_timeout = '15s';
UPDATE providers SET interval_ms = 750 WHERE provider = 'audiodb' AND interval_ms = 2500;
UPDATE sources SET state = 'waiting', attempts = 0, error = NULL, retry_at = now()
WHERE provider = 'audiodb' AND state IN ('ready', 'missing', 'failed');
