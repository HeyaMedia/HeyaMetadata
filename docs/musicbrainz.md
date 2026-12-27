# MusicBrainz mirror

This guide explains how to import MusicBrainz, keep the copy up to date and answer the MusicBrainz API from it. The mirror is optional.

The `heya-metadata musicbrainz` commands import [MusicBrainz JSON snapshots](https://musicbrainz.org/doc/Development/JSON_Data_Dumps) and [MetaBrainz hourly JSON packets](https://metabrainz.org/api/).
You need no MusicBrainz server.
The import keeps existing Heya identifiers and creates no provider requests.
[Run the service](operations.md) covers deployment and schedules.

## Storage

PostgreSQL keeps MusicBrainz in the music tables, as described in [the schema notes](../migrations/README.md). Every field has its own column. MusicBrainz repeats artists, labels and recordings inside each release. Heya stores each one once and puts a complete record together when you read it.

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
- Run `heya-metadata musicbrainz sync` hourly from a timer. It reads every packet that the feed has. Use `--max-packets` to stop after a number of packets.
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

## Answer the MusicBrainz API

Programs that ask MusicBrainz can ask this service instead. It answers the read requests of `/ws/2` from our own copy, as JSON.

It asks for no token and is off by default. There are two ways to switch it on, and both can be on together:

- `HEYA_METADATA_MUSICBRAINZ_LISTEN`, for example `0.0.0.0:3073`, gives it a port of its own without limits for each caller. Keep that port inside a trusted network.
- `HEYA_METADATA_MUSICBRAINZ_PUBLIC=true` answers `/ws/2` at the ordinary address too, for everybody who reaches it.

At the public address a visitor may send 60 searches and 120 other requests a minute. Two of them can be at work at the same time. After that the answer is 429 with `Retry-After`. All visitors together have four places and a few database connections of their own. When the places are taken, the answer is 503 after a second.

Good answers can be cached: five minutes by the client, and an hour by a proxy that reads `CDN-Cache-Control`, such as Cloudflare. They have an `ETag` that changes with each packet. A search that was cut short and a missing record may be kept for five minutes. 429, 503 and other failures are never cached. Answers from a cache do not count against a visitor.

Answers are JSON whatever `Accept` says. A client that needs XML has to ask MusicBrainz.

### License

The core data of MusicBrainz is in the public domain (CC0). Annotations, tags, genres and ratings are under [CC BY-NC-SA 3.0](https://creativecommons.org/licenses/by-nc-sa/3.0/): name MusicBrainz as the source, do not use them commercially, and share changes under the same terms. Every search and each request whose `inc` asks for them says so in a `Link` header with `rel="license"`.

### Supported requests

| Request | Supported |
| --- | --- |
| Lookup | `artist`, `label`, `recording`, `release`, `release-group`, `isrc` |
| Browse | `release-group` and `recording` by `artist`; `release` by `artist`, `label`, `recording` or `release-group`; filters `type` and `status` |
| Search | `artist`, `label`, `recording`, `release`, `release-group` |

`inc` works as in the original. Search takes phrases, words, `AND`, and `OR` between values of one field. The fields are:

- `artist`: `artist`, `alias`, `sortname`, `arid`
- `label`: `label`, `alias`, `sortname`, `laid`
- `recording`: `recording`, `artist`, `arid`, `rid`, `isrc`
- `release`: `release`, `artist`, `arid`, `reid`, `barcode`
- `release-group`: `releasegroup`, `artist`, `arid`, `rgid`, `firstreleasedate` as a range, `primarytype`

Differences from the original:

- A search finds only names that hold every word. The original also lists names with some of them.
- A search for a title without an artist ranks and counts at most the first few thousand that fit. When recordings, releases or release groups with exactly this title fill the page, only those are searched and counted.
- A search for an artist without a title ranks and counts at most 2,000 records. Browsing gives all of them.
- A search with very common words ends after a few seconds. It then gives the records with exactly this title, or status 503 when there are none.
- A form or field that is not supported answers 400, never an empty list.
- An ID that MusicBrainz merged into another answers 404. Our copy does not know what it became.
- There is no XML, and nothing can be submitted.

At most four requests run at the same time, on connections that can only read. A statement ends after ten seconds. A request that finds no place answers 503 with `Retry-After`.
