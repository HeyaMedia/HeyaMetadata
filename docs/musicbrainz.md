# MusicBrainz source mirror

The `heya-metadata musicbrainz` commands import [MusicBrainz JSON snapshots](https://musicbrainz.org/doc/Development/JSON_Data_Dumps) and [MetaBrainz hourly JSON packets](https://metabrainz.org/api/).
You can browse published records without running a MusicBrainz server.
The import preserves existing Heya identifiers and creates no provider requests.
See [operations](operations.md) for deployment and scheduling.

## Storage

PostgreSQL keeps MusicBrainz in the music tables, as described in [the schema notes](../schema/README.md). Every field has its own column. MusicBrainz repeats artists, labels and recordings inside each release. Heya stores each one once and puts a complete record together when you read it.

One writer runs at a time. Connect to PostgreSQL directly or through session pooling so it can hold its lock.

## First run

Run `heya-metadata migrate`. Install GnuPG including `gpgv`. Check the signing key fingerprint against the [MusicBrainz signing instructions](https://musicbrainz.org/doc/Development/JSON_Data_Dumps). The CLI checks the pinned signer on every signature. Keep the keyring read-only for the importer.

```sh
signer_fingerprint=D5E63B4BDCCE195642948684B8FC2375C777580F
curl -fsS "https://keyserver.ubuntu.com/pks/lookup?op=get&search=0x$signer_fingerprint" -o musicbrainz.asc
gpg --show-keys --with-fingerprint musicbrainz.asc
gpg --dearmor --output musicbrainz.gpg musicbrainz.asc
export HEYA_METADATA_MUSICBRAINZ_KEYRING="$PWD/musicbrainz.gpg"
```

A snapshot reads every type. `--types` limits it to some of `area`, `artist`, `event`, `instrument`, `label`, `place`, `recording`, `release`, `release-group`, `series` and `work`. Into empty tables it loads the whole export through the same code as the hourly updates, which takes a long time.

```sh
heya-metadata musicbrainz snapshot
heya-metadata musicbrainz status
```

The importer resolves [LATEST](https://data.metabrainz.org/pub/musicbrainz/data/json-dumps/LATEST) once, checks the signature on `SHA256SUMS`, then checks each archive against it. To import downloaded files, pass a dated directory with `SHA256SUMS`, `SHA256SUMS.asc` and the `*.tar.xz` files to `snapshot --directory`.

## Hourly updates

Set `HEYA_METADATA_METABRAINZ_TOKEN` from the account's secret store in the sync process only. The token is unnecessary for public snapshots, offline imports and reads. Choose one of these scheduling methods.

- Run `heya-metadata cron resume musicbrainz_sync` with a [scheduler and worker](operations.md#schedules) after the first snapshot. Give the worker access to the keyring and feed token.
- Run `heya-metadata musicbrainz sync` hourly from a timer. It attempts up to 24 consecutive sequences per run. Use `--max-packets 72` during catch-up. The upper limit is 168.
- Run `heya-metadata musicbrainz sync --follow` under a supervisor. It releases the connection and lock between polls, waits an hour after each pass and exits on errors. Use a restart delay and alert on persistent failures.

`replication-info` gives an upper bound. [MetaBrainz can omit a file](https://metabrainz.org/api/) when no entities of that type changed. If at least one type has a verified archive, Heya publishes the hour and records which types returned 404. At the start of each sync, Heya rechecks only the omitted types in the last two published hours. A late file fills its original hour without moving the checkpoint backwards. The next snapshot reconciles older omissions.

If all files are absent, Heya waits for the newest two packets. For an older hour it looks for later recording files. When there are some, the feed skipped that hour and Heya notes it as a gap. A missing or invalid signature, an unexpected schema or sequence number, or any other HTTP failure stops the import. The last committed packet remains queryable.

`status` groups absent files in `omissions_by_kind` and counts the ones eligible for an automatic retry in `files_to_recheck`. The existing `gaps` and `first_gaps` fields count and list file omissions, including quiet hours. Check the sync job outcome for actual failures.

For an offline replay, place `replication-info` and `json-dumps/json-dump-N/{kind}.tar.xz` plus matching `.asc` files under a directory and run `sync --directory /path/to/spool`. To apply one packet or repair all missing types at one sequence, run `heya-metadata musicbrainz apply 191282 /path/to/json-dump-191282`. Replaying an already covered hour is a no-op. Skipping ahead is refused.

## Full reconciliation

Run `heya-metadata musicbrainz snapshot` weekly, and after a gap that the feed cannot fill. It compares the signed export with the tables and writes only what differs.

An hourly packet never deletes a record because it is missing. A full export removes the records that it no longer has, after all of it was read. It stops if more than one percent of a type would go. Check the export before you pass `--allow-removals`.

## Read the data

Open `/catalog?group=music` to browse artists, ordered by their latest release. Updates keep those dates current for the artists that they touch.

Use `musicbrainz get artist <mbid>`, `musicbrainz groups <artist-mbid>` or `musicbrainz releases <release-group-mbid>`. Both lists put the newest dates first.

Review [MusicBrainz data licensing](https://musicbrainz.org/doc/About/Data_License) and your account terms before sharing data.

## Capacity

Reserve space in `HEYA_METADATA_DATA_DIR` for the largest compressed archive. Downloads go to its `musicbrainz` folder. Set `HEYA_METADATA_MUSICBRAINZ_CACHE_DIR` to reuse a download from the same filesystem.

The importer accepts schema 31 and JSON schema 1. A compressed export file can reach 64 GiB and an hourly file 2 GiB.
