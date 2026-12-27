-- Installations that made their identity themselves. The others got a token
-- from the operator and go first at the providers.
ALTER TABLE clients ADD COLUMN open boolean NOT NULL DEFAULT false;
