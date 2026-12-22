-- With `token IN (SELECT token FROM heya_visible)` every lookup by ID first
-- read all published tokens, more than 200,000 rows to return one document.
-- A filter on entity_id reaches both sides of this join. Do not join on
-- language too: a filter on it then keeps the ID filter from the right side.
CREATE OR REPLACE VIEW heya_catalog AS
SELECT d.*, d.votes AS votes, d.has_cover AS has_cover, d.companies AS companies, d.company_text AS company_text
FROM heya_catalog_docs AS d
SEMI LEFT JOIN (SELECT entity_id, token FROM heya_visible FINAL) AS v USING (entity_id, token)
