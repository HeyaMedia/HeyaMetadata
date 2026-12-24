-- Deezer takes about 50 requests in 5 seconds. This stays well below that.
UPDATE providers SET interval_ms = 250, slots = 4
WHERE provider = 'deezer' AND interval_ms = 1100 AND slots = 1;
