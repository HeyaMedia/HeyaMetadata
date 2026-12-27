# Database schema

These migrations create the schema `heya` in PostgreSQL 18. The service applies them with `heya-metadata migrate`.
The comments in [0001_tables.sql](0001_tables.sql) explain the tables. The later files change them.

Add a new numbered file for each change. Never edit a migration that is on `main`, because databases store its checksum.

## Rules for the code

- Unqualified table names resolve to `heya`. Only the extension `pg_trgm` is in `public`.
- `items.id` stays inside the service. The API shows `items.uuid`. For a MusicBrainz record that is its MusicBrainz ID.
- API kinds and `item_kind` differ in some names. See [Names of kinds](#names-of-kinds).
- An item without a row in `sources` is only a mention. A MusicBrainz record is complete without one (`musicbrainz_records`).
- A provider writes only rows with its own `provider`. It inserts, updates and deletes the difference, never the whole set.
- `items` and the kind tables hold chosen values. They are chosen when an answer arrives.
- A name is compared with `fold(...)`. Words are searched with `words(...) @@ ...`. Part of a word uses `lower(...) LIKE` with the trigram index.
- No JSON columns and no copies of finished records.
- Prefer one statement for each table for many items. Avoid a statement for each row.

## Names of kinds

| API | `item_kind` |
| --- | --- |
| `tv`, `anime` | `show`, with `shows.anime` |
| `anime_season` | `season` |
| `anime_episode` | `episode` |
| `release_group` | `album` |
| `recording` | `song` |
| `network` | `company` |
