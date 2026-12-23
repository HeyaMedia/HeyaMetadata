# Database schema

These migrations create the schema `heya`. [METADATA-TABLES.md](../../METADATA-TABLES.md) explains every table and the rules.

## Rules for the code

- Unqualified table names resolve to `heya`. Nothing reads `public` or `mb`, except the files in `import/`.
- `items.id` stays inside the service. The API shows `items.uuid`. For a MusicBrainz record that is its MusicBrainz ID.
- API kinds and `item_kind` differ in some names: `tv` and `anime` are `show` (with `shows.anime`), `anime_season` is `season`, `anime_episode` is `episode`, `release_group` is `album`, `recording` is `song`, `network` is `company`. The API contract does not change.
- An item without a row in `sources` is only a mention. A MusicBrainz record is complete without one (`musicbrainz_records`).
- A provider writes only rows with its own `provider`. It inserts, updates and deletes the difference, never the whole set.
- `items` and the kind tables hold chosen values. They are chosen when an answer arrives.
- A name is compared with `fold(...)`. Words are searched with `words(...) @@ ...`. Part of a word uses `lower(...) LIKE` with the trigram index.
- No JSON columns, no copies of finished records, no fallback to the old tables.
- Prefer one statement per table for many items. Avoid a statement per row.
