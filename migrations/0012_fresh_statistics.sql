-- PostgreSQL refreshes statistics once a tenth of a table has changed, and
-- cleans up after a fifth. For tables with millions of rows that is months.
ALTER TABLE items SET (autovacuum_analyze_scale_factor=0.01,autovacuum_vacuum_scale_factor=0.02,autovacuum_vacuum_insert_scale_factor=0.02);
ALTER TABLE songs SET (autovacuum_analyze_scale_factor=0.01,autovacuum_vacuum_scale_factor=0.02,autovacuum_vacuum_insert_scale_factor=0.02);
ALTER TABLE tracks SET (autovacuum_analyze_scale_factor=0.01,autovacuum_vacuum_scale_factor=0.02,autovacuum_vacuum_insert_scale_factor=0.02);
ALTER TABLE links SET (autovacuum_analyze_scale_factor=0.01,autovacuum_vacuum_scale_factor=0.02,autovacuum_vacuum_insert_scale_factor=0.02);
ALTER TABLE releases SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE albums SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE artists SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE discs SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE titles SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE descriptions SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE external_ids SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE item_genres SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
ALTER TABLE artist_credit_names SET (autovacuum_analyze_scale_factor=0.02,autovacuum_vacuum_scale_factor=0.05,autovacuum_vacuum_insert_scale_factor=0.05);
