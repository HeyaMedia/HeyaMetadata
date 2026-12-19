-- In ClickHouse mode these are publication receipts. Documents and the
-- visible generation are stored in ClickHouse. A failed PostgreSQL
-- transaction leaves no delivery request, so its document stays invisible.
ALTER TABLE projection ADD COLUMN catalog_digest bytea;
CREATE TABLE catalog_delivery (
    version bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    entity_id uuid NOT NULL,
    language text NOT NULL,
    token uuid NOT NULL UNIQUE
);
-- Existing relational plans (e.g. resolving a season's numbering against
-- local claims) consume only a request's bounded ClickHouse result in memory.
-- This schema is on the search path solely inside a scoped read transaction.
CREATE SCHEMA heya_read;
CREATE VIEW heya_read.projection AS
SELECT entity_id,language,revision,body::jsonb AS body,links::jsonb AS links,
       localized::jsonb AS localized,names
FROM jsonb_to_recordset(nullif(current_setting('heya.documents', true),'')::jsonb)
AS r(entity_id uuid,language text,revision bigint,body text,links text,localized text,names text[]);

ALTER TABLE service_identity ADD COLUMN catalog_storage text NOT NULL DEFAULT 'postgres'
    CHECK (catalog_storage IN ('postgres','clickhouse'));
