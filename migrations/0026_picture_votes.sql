-- What TMDB users voted for a picture. Fanart.tv counts upvotes in `likes`,
-- which Heya's own choice of a picture reads, so these stand apart.
ALTER TABLE artwork ADD COLUMN votes integer, ADD COLUMN score real;
