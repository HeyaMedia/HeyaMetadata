-- When a concert starts, on the clocks of its place. `starts_at` is the moment
-- alone, and does not say what those show.
ALTER TABLE source_concerts ADD COLUMN local_time time;
