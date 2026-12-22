# MusicBrainz source mirror

The `heya-metadata musicbrainz` commands import [MusicBrainz JSON snapshots](https://musicbrainz.org/doc/Development/JSON_Data_Dumps) and [MetaBrainz hourly JSON packets](https://metabrainz.org/api/).
You can browse published records without running a MusicBrainz server.
The import preserves existing Heya identifiers and creates no provider requests.
See [operations](operations.md) for deployment and scheduling.

## Storage

For a new installation, use the [ClickHouse catalog](operations.md#clickhouse-catalog).
Set `HEYA_METADATA_MUSICBRAINZ_READ=true` on the server and worker.
ClickHouse stores the records, full-text index, active batches, sequence, and gaps.

| Table | One row for each |
| --- | --- |
| `heya_mb_item` | Artist, release group, release, recording, work, label, area, place, event, series or instrument |
| `heya_mb_track` | Track of a release, including pregap and data tracks |
| `heya_mb_link` | Relationship, such as a composer, conductor, performer, band member or website |

Every field has its own column. MusicBrainz repeats artists, labels and recordings inside each release.
Heya stores each of them once and puts a complete record back together when you read it.
MusicBrainz publishes most recordings only inside releases. The importer gives each one its own row, so a song search doesn't open any releases.
ClickHouse tables have numbered migrations in `src/archive/schema`. `heya-metadata musicbrainz snapshot` applies new ones first.

PostgreSQL serializes writers with an advisory lock.

The importer checks each compressed file against the signed inventory.
It reads the JSON on several threads and sends compressed rows to ClickHouse in bounded chunks.
If the connection drops, the importer sends the same chunk again. ClickHouse recognizes a chunk that it already saved.
After processing the archive, it checks the schema, the sequence and the row count of each table.
Only the ClickHouse manifest publishes those rows.

Use `heya-metadata musicbrainz snapshot --types all --progressive` to browse verified types during the first import.
Artists and release groups load first. Releases load last.
If an archive fails, the previous types remain available.
Retry the same command against the same remote inventory to skip published types.
Without `--progressive`, publication waits for the entire snapshot.
Use the default atomic publication for routine reconciliation.

Open `/catalog?group=music` to see imported and locally identified artists together.
The default order uses the latest release through the current UTC date.
Future releases do not hide an earlier release. Artists without a dated release appear last.
ClickHouse caches release dates and the corresponding release group for each published snapshot and day.

Artist cards prefer saved artwork. If MusicBrainz links to a single Deezer artist,
the image cache can request a 250-pixel portrait directly. If no portrait is available,
the card tries the latest eligible release group's [front cover](https://musicbrainz.org/doc/Cover_Art_Archive/API).
Hover over the image to see its source. A missing cover leaves the artist's initials in place.
These previews stay on the card. They never become profile artwork or start a metadata lookup.

Open `/catalog/{musicbrainz_id}` to read an artist or release group.
Old MusicBrainz detail URLs redirect to the catalog. Entries without a MusicBrainz identifier keep their Heya address.
The first read publishes verified local links and credits through the same catalog as other providers.
The worker uses confirmed identifiers to request missing details and artwork.
Search, lists, image requests and progress checks cannot start this work.

The worker checks the artist release-date index every five minutes.
It prepares a new index after a publication or a new UTC day and renews the index before it expires.
A page can also build a missing index if the worker has not prepared it yet.
The catalog reuses recently ranked identifiers for up to a minute. A new publication invalidates that cache.

Use `/music/brainz?kind=release-group` to browse release groups, editions and track credits.
During a progressive import, an album can show tracks from a matched storefront edition.
Once releases publish, opening the album also picks up its MusicBrainz editions.
The artist page includes up to 2,000 release groups in the combined discography.
For larger catalogs, follow the additional release pages.
MusicBrainz uses the Various Artists credit for compilations. Heya pages through those groups directly in ClickHouse and skips automatic artist enrichment for that credit.

Use `heya-metadata musicbrainz prune` to remove up to 500 abandoned or superseded batches after 24 hours.
The command verifies active batches first and requires ClickHouse mutation privileges.

For a separate legacy PostgreSQL catalog, set `HEYA_METADATA_MUSICBRAINZ_STORAGE=clickhouse` to use the direct importer.
The standalone PostgreSQL mirror remains available with `HEYA_METADATA_MUSICBRAINZ_STORAGE=postgres`.
Use the same storage setting for all roles.

## First run

Configure both databases as described in [ClickHouse catalog](operations.md#clickhouse-catalog).
Use separate databases for a trial.
Connect to PostgreSQL directly or through session pooling to preserve the advisory lock.
Only the standalone PostgreSQL mirror requires temporary tables across transactions.

Build from the repository root and install the binary on the server. Provide `HEYA_METADATA_DATABASE_URL` using the service's secret configuration. Use the binary directly on the target machine. The development Makefile selects the local Compose database.

```sh
cargo build --locked --release -p heya-metadata
export PATH="$PWD/target/release:$PATH"
export HEYA_METADATA_CATALOG_STORAGE=clickhouse
export HEYA_METADATA_MUSICBRAINZ_STORAGE=clickhouse
heya-metadata migrate
heya-metadata archive enable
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

`replication-info` gives an upper bound. [MetaBrainz can omit a file](https://metabrainz.org/api/) when no entities of that type changed. If at least one selected type has a verified archive, Heya publishes the hour and records which types returned 404. At the start of each sync, Heya rechecks only the omitted types in the last two published hours. A late file fills its original hour without moving the checkpoint backwards. The next snapshot reconciles older omissions.

If all selected files are absent, Heya keeps the checkpoint unchanged. It waits for the newest two packets and reports an error for an older empty hour. Select active streams alongside sparse ones. A missing or invalid signature, an unexpected schema or sequence number, or any other HTTP failure stops the import. The last committed packet remains queryable.

`status` groups absent files in `omissions_by_kind` and counts the ones eligible for an automatic retry in `files_to_recheck`. The existing `gaps` and `first_gaps` fields count and list file omissions, including quiet hours. Check the sync job outcome for actual failures.

For an offline replay, place `replication-info` and `json-dumps/json-dump-N/{kind}.tar.xz` plus matching `.asc` files under a directory and run `sync --directory /path/to/spool`. To apply one packet or repair all missing types at one sequence, run `heya-metadata musicbrainz apply 191282 /path/to/json-dump-191282`. Replaying an already covered hour is a no-op. Skipping ahead is refused.

### Reconciliation and removals

Run `heya-metadata musicbrainz snapshot` periodically using the existing selection, for example weekly for artists and groups. Schedule this separately from hourly sync. A concurrent writer gets a lock error. Use the same command after an unrecoverable feed gap. To add types include the previous ones and use an inventory at or beyond the current sequence. Pause hourly sync as necessary.

A missing file or row in an hourly packet never deletes anything. [Upstream's deletion test](https://github.com/metabrainz/musicbrainz-server/blob/4ce1fbd44e5c35a605a66fb9063833d5cff817b7/t/script/DumpJSON.t#L542-L565) illustrates why the hourly JSON feed alone cannot identify every removal. A verified full inventory withdraws only absent mirror rows at or before its sequence. It preserves newer hourly observations, closes covered gaps and never moves the checkpoint backwards. A standalone recording may have become part of a release. Absence does not prove a merge or deletion in Heya.

## Artist identity reconciliation

`heya-metadata musicbrainz link-artists --artist HEYA_UUID --limit 100` checks a single artist's linked artists against the local mirror. Omit the artist for a catalogue page. Pass the returned `next` as `--after` to continue. Only MusicBrainz URL relations with a unique external ID can connect claims. Conflicting published records and audited decisions remain protected. No network lookups are queued. With mirror reads enabled, incoming artist similarity sections check a bounded page automatically.

## Read the data

Use `musicbrainz get`, `groups`, `releases` and `status` for either store.
Use `musicbrainz check <type> <archive>` to compare a sample of records from the tables with their source documents. The sample isn't published.
The `groups` and `releases` commands return complete lists.
The worker reads up to 100 release groups or editions per page.
Use `musicbrainz get artist <mbid>`, `musicbrainz groups <artist-mbid>`, or `musicbrainz releases <release-group-mbid>`.
Both lists use newest dates first.
Review [MusicBrainz data licensing](https://musicbrainz.org/doc/About/Data_License) and your account terms before sharing data.

## Capacity and verification

Reserve space in `HEYA_METADATA_DATA_DIR` for the largest compressed archive. Downloads go to its `musicbrainz` folder.
Set `HEYA_METADATA_MUSICBRAINZ_CACHE_DIR` to reuse a previous download on the same filesystem as the data directory.
The importer checks each cached file against the current signed inventory and keeps the original file.
Allow space for ClickHouse merges and overlapping inventories.
Only the standalone PostgreSQL mirror needs temporary PostgreSQL storage for a full inventory.

The importer accepts schema 31 and JSON schema 1.
ClickHouse accepts release records up to 256 MiB because box sets include all discs, tracks, and credits on one line.
Other record types and the standalone PostgreSQL importer retain the 64 MiB limit.
These limits exclude the newline. The XZ decoder has a separate 128 MiB memory limit.
A compressed snapshot file can reach 64 GiB. An hourly file can reach 2 GiB.

Run `make acceptance` for the PostgreSQL checks and `make columnar` for ClickHouse.
The tests use synthetic archives. Keep `gpgv` and the verified signing keyring enabled for real imports.
