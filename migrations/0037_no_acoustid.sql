-- Every media server asks AcoustID itself, with the key of its own owner.
SET LOCAL lock_timeout = '15s';

DELETE FROM providers WHERE provider = 'acoustid';
