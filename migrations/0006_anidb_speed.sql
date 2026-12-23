-- AniDB bans clients that ask too fast.
UPDATE providers SET interval_ms = 10000 WHERE provider = 'anidb' AND interval_ms < 10000;
