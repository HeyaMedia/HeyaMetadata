# MusicBrainz source mirror

The optional `heya-metadata musicbrainz` commands import [MusicBrainz JSON snapshots](https://musicbrainz.org/doc/Development/JSON_Data_Dumps) and [MetaBrainz hourly JSON packets](https://metabrainz.org/api/) into the configured storage backend. There is no MusicBrainz server to run. The ordinary Heya worker continues to use its existing providers by default. See [operations](operations.md) for deployment and scheduling. Importing the mirror does not publish titles, alter Heya UUIDs or enqueue requests.

## Storage

The first snapshot defaults to ClickHouse in hybrid mode. Select storage **before the first snapshot** on an empty mirror. Existing subscriptions retain their storage choice.

To override the [storage default](operations.md#hybrid-storage), set `HEYA_METADATA_MUSICBRAINZ_STORAGE` to `clickhouse` or `postgres`.

Set `HEYA_METADATA_MUSICBRAINZ_READ=true` on both the API and worker to try the mirror for requested MBIDs and artist discography pages. This works with either mirror backend. Fresh published records remain the first cache. A local hit consumes no HTTP start slot. A miss, unsupported key or five-second mirror timeout falls back to normal rate-limited provider handling. Explicit pauses and long provider blocks still apply. The existing identity and completeness checks protect publication.

For ClickHouse imports, PostgreSQL temporarily stages the selected inventory for signature, schema and duplicate checks. The importer streams the documents from staging to immutable ClickHouse batches, verifies row counts, then commits the active batch IDs and checkpoint together in PostgreSQL. `mb_index.document` stays empty in this mode. ClickHouse stores the JSONB serialization as a Zstd-compressed string, preserving partial dates and explicit nulls. Group queries validate the newest version of each credit. A newer inventory supersedes old batches, while newer hourly records remain active.

Run `heya-metadata musicbrainz prune` to remove up to 500 superseded batches older than 24 hours. It verifies the active inventory first and requires ClickHouse mutation privileges. An upload interrupted before PostgreSQL publication may leave invisible rows without a manifest entry. The pruning command deliberately leaves such rows alone. Pilot a restore and measure peak disk use before a full deployment. The prototype still needs working space for temporary staging, overlap between snapshots and ClickHouse merges.

## First run

Use PostgreSQL 18 with LZ4 support and a database owned by Heya Metadata. Use a separate database for a trial. The role needs permission to create a schema and temporary tables. Run directly against PostgreSQL or through session pooling. The importer holds a session advisory lock and uses temporary tables across transactions.

Build from the repository root and install the binary on the server. Provide `HEYA_METADATA_DATABASE_URL` using the service's secret configuration. Use the binary directly on the target machine. The development Makefile selects the local Compose database.

```sh
cargo build --locked --release -p heya-metadata
export PATH="$PWD/target/release:$PATH"
heya-metadata migrate
heya-metadata musicbrainz status
```

Install GnuPG including `gpgv`. Check the signing key fingerprint against the [MusicBrainz signing instructions](https://musicbrainz.org/doc/Development/JSON_Data_Dumps). The CLI checks the pinned signer on every signature. Keep the keyring read-only for the importer.

```sh
signer_fingerprint=D5E63B4BDCCE195642948684B8FC2375C777580F
curl -fsS "https://keyserver.ubuntu.com/pks/lookup?op=get&search=0x$signer_fingerprint" -o musicbrainz.asc
gpg --show-keys --with-fingerprint musicbrainz.asc
gpg --dearmor --output musicbrainz.gpg musicbrainz.asc
export HEYA_METADATA_MUSICBRAINZ_KEYRING="$PWD/musicbrainz.gpg"
```

A small smoke test uses a **disposable** database. This creates a real subscription to instruments in that database.

```sh
heya-metadata musicbrainz snapshot --types instrument
heya-metadata musicbrainz status
```

On the permanent database, start with the desired set of types. The initial default is `artist,release-group`. Adding `release` gives editions and nested tracks. The separate `recording` file covers standalone recordings. Use `--types all` only after sizing the machine. The eleven supported names are `area`, `artist`, `event`, `instrument`, `label`, `place`, `recording`, `release`, `release-group`, `series` and `work`.

```sh
heya-metadata musicbrainz snapshot --types artist,release-group
heya-metadata musicbrainz status
```

The importer resolves [LATEST](https://data.metabrainz.org/pub/musicbrainz/data/json-dumps/LATEST) once, verifies the signature on `SHA256SUMS`, then verifies each archive against that manifest. For resumable downloads on a slow link, use your downloader to prepare one dated directory containing `SHA256SUMS`, `SHA256SUMS.asc` and the selected `*.tar.xz` files. Pass that directory to `snapshot --directory /path/to/snapshot`. An hourly file cannot substitute for an inventory just because it has the same filename.

## Hourly updates

Set `HEYA_METADATA_METABRAINZ_TOKEN` from the account's secret store in the sync process only. The token is unnecessary for public snapshots, offline imports and reads. Choose one of these scheduling methods.

- Run `heya-metadata cron resume musicbrainz_sync` with a [scheduler and worker](operations.md#schedules) after the first snapshot. Give the worker access to the keyring and feed token.
- Run `heya-metadata musicbrainz sync` hourly from a timer. It attempts up to 24 consecutive sequences per run. Use `--max-packets 72` during catch-up. The upper limit is 168.
- Run `heya-metadata musicbrainz sync --follow` under a supervisor. It releases the connection and lock between polls, waits an hour after each pass and exits on errors. Use a restart delay and alert on persistent failures.

`replication-info` gives an upper bound. Each hourly file needs its detached signature and the expected replication number. A missing file in the newest two sequences pauses the pass with the checkpoint unchanged for that hour. Older missing files may mean a quiet hour. If at least one selected type has a signed archive, the CLI records each such HTTP 404 in `mb_index.gap` and advances. If all selected types are missing, the command stops. Select active streams alongside sparse ones. A failed signature, missing signature, unexpected schema or other HTTP failure stops the import. The last committed packet remains queryable.

Inspect `status` for the first 20 unconfirmed gaps and their total. The sequence alone does not establish completeness. For an offline replay, place `replication-info` and `json-dumps/json-dump-N/{kind}.tar.xz` plus matching `.asc` files under a directory and run `sync --directory /path/to/spool`. To apply one packet or repair all missing types at one sequence, run `heya-metadata musicbrainz apply 191282 /path/to/json-dump-191282`. Replaying an already covered hour is a no-op. Skipping ahead is refused.

### Reconciliation and removals

Run `heya-metadata musicbrainz snapshot` periodically using the existing selection, for example weekly for artists and groups. Schedule this separately from hourly sync. A concurrent writer gets a lock error. Use the same command after an unrecoverable feed gap. To add types include the previous ones and use an inventory at or beyond the current sequence. Pause hourly sync as necessary.

A missing file or row in an hourly packet never deletes anything. [Upstream's deletion test](https://github.com/metabrainz/musicbrainz-server/blob/4ce1fbd44e5c35a605a66fb9063833d5cff817b7/t/script/DumpJSON.t#L542-L565) illustrates why the hourly JSON feed alone cannot identify every removal. A verified full inventory withdraws only absent mirror rows at or before its sequence. It preserves newer hourly observations, closes covered gaps and never moves the checkpoint backwards. A standalone recording may have become part of a release. Absence does not prove a merge or deletion in Heya.

## Artist identity reconciliation

`heya-metadata musicbrainz link-artists --artist HEYA_UUID --limit 100` checks a single artist's linked artists against the local mirror. Omit the artist for a catalogue page. Pass the returned `next` as `--after` to continue. Only MusicBrainz URL relations with a unique external ID can connect claims. Conflicting published records and audited decisions remain protected. No network lookups are queued. With mirror reads enabled, incoming artist similarity sections check a bounded page automatically.

## Read the data

Use `musicbrainz get`, `groups`, `releases` and `status` for either store. The SQL examples below refer to PostgreSQL storage.

`mb_index.document` is a plain table keyed by `(kind, mbid)`. The other columns are `sequence`, `raw_bytes` and `body jsonb COMPRESSION lz4`. PostgreSQL chooses which values to compress. The JSON is queryable directly. A partial GIN index covers release-group artist credits and a partial B-tree index covers the release-group ID inside each release.

```sql
SELECT mbid, body->>'name' AS name
FROM mb_index.document WHERE kind='artist' AND mbid=$1;

SELECT mbid, body->>'title' AS title
FROM mb_index.document
WHERE kind='release-group'
  AND body->'artist-credit' @> jsonb_build_array(
      jsonb_build_object('artist', jsonb_build_object('id', $1::uuid)));

SELECT mbid, body->>'title' AS title
FROM mb_index.document
WHERE kind='release' AND body#>>'{release-group,id}'=$1;
```

The same lookups are available as `musicbrainz get artist <mbid>`, `musicbrainz groups <artist-mbid>` and `musicbrainz releases <release-group-mbid>`. The two lists sort newest first. Identifiers are MusicBrainz UUIDs. The mirror has no public HTTP routes. Review [MusicBrainz data licensing](https://musicbrainz.org/doc/About/Data_License) and the account's feed terms before sharing imported fields.

## Capacity and verification

Allow room in `TMPDIR` for the largest compressed archive, including when reading from a local directory. PostgreSQL needs the live index, a temporary staging table for the entire selected inventory, space for query execution, and WAL. The importer streams bounded batches into binary COPY. It limits each JSON line to 64 MiB, the XZ decoder to 128 MiB, a compressed snapshot file to 64 GiB and an hourly file to 2 GiB. Input must use database schema 31 and JSON schema 1. The schema marker comes after the data, so publication waits for all checks to finish. A failed staging run restarts the current packet or snapshot from the beginning. Earlier committed hours remain intact.

Allow space for simultaneous inventories, PostgreSQL staging and ClickHouse merges. Run a capacity test on the deployment hardware before importing the full catalogue. The instrument smoke test checks the import path and signatures only.

Run `make acceptance` for the PostgreSQL mirror checks and `make columnar` for ClickHouse. The tests use synthetic archives. Keep `gpgv` and the verified signing keyring enabled for real imports.
