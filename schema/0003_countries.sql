-- Production countries and spoken languages, in the order of the provider.
ALTER TABLE movies ADD COLUMN country_ids smallint[], ADD COLUMN language_ids smallint[];
ALTER TABLE shows ADD COLUMN country_ids smallint[], ADD COLUMN language_ids smallint[];
