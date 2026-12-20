# Running Heya Metadata

[Local setup](../README.md) · [Provider settings](providers.md) · [MusicBrainz](musicbrainz.md) · [Verification](#verification)

[Service roles](#service-roles) · [Schedules](#schedules) · [ClickHouse catalog](#clickhouse-catalog) · [Hybrid storage](#hybrid-storage) · [Backup and restore](#backup-and-restore) · [Image cache](#image-cache) · [Operator commands](#operator-commands) · [Anime mappings](#anime-mappings)

## Service roles

Set `HEYA_METADATA_DATABASE_URL` to the same PostgreSQL database for every role. Run `heya-metadata migrate` before deploying the new binary. The API, scheduler and workers can run in one process or on different hosts.

```sh
# One process
heya-metadata serve --cron --worker

# Or three processes
heya-metadata serve
heya-metadata cron
heya-metadata worker
```

Other combinations include `serve --cron` with a separate worker and `worker --cron` with a separate HTTP server. `HEYA_METADATA_CRON=true` enables cron inside either role. `HEYA_METADATA_WORKER=true` adds a worker to HTTP. Only processes running a worker need provider credentials. SIGINT or SIGTERM stops dispatch, drains requests and gives the worker 15 seconds to finish before cancelling remaining work.

For local development, `make dev` runs the watched loopback catalogue with cron enabled. Start `make worker` separately. Set `HEYA_METADATA_CRON=false` on the watched process to split it out with `make cron`. Use `make all-in-one` to run all roles together without a watcher. These Make targets always point to local Compose.

For deployment, run the binary directly. The workspace Make targets select the development database. The default listener is `127.0.0.1:3071`. Set `HEYA_METADATA_LISTEN` to override it and `HEYA_METADATA_PUBLIC_URL` to set the base for shared links. Terminate TLS at the network boundary and keep health, stats and docs on a trusted network. Only the operator can review editions and read the evidence tabs. The operator sends requests from the server itself to a loopback address, without proxy forwarding headers.

Use `/health/live` for HTTP, `/health/ready` for database and migration checks, and `/stats` for provider and queue activity. Use `--log-json` for structured logs and `RUST_LOG` for filtering.

## Container

The image runs as UID and GID 10001, listens on port 3071 and defaults to `serve`. It includes CA certificates and `gpgv`. Mount a verified MusicBrainz keyring separately for mirror imports. Give the import process writable temporary storage sized for its archives.

Put `HEYA_METADATA_DATABASE_URL` and the [ClickHouse catalog settings](#clickhouse-catalog) in a private environment file outside the repository. Set `HEYA_ENV_FILE` to its path. Make sure both databases are reachable from the container. This example initializes fresh databases and publishes HTTP on the host's loopback interface.

```sh
image=ghcr.io/heyamedia/heya-metadata:latest
docker pull "$image"
docker run --rm --env-file "$HEYA_ENV_FILE" "$image" migrate
docker run --rm --env-file "$HEYA_ENV_FILE" "$image" archive enable
docker run --rm --env-file "$HEYA_ENV_FILE" -p 127.0.0.1:3071:3071 "$image" serve
```

Pass `worker` or `cron` in place of `serve` for separate processes, or use `serve --worker --cron` to run them together. Configure [provider credentials](providers.md) on workers and [ClickHouse](#hybrid-storage) on all participating processes.

`serve` also serves the catalogue website, with the same pages and controls on every listener. Put a public site behind a proxy that adds forwarding headers, such as Cloudflare. Visitors can play, preview and load details. These actions accept the requested host's origin and the origin of `HEYA_METADATA_PUBLIC_URL`. Each visitor has a per-minute allowance, and crawlers cannot start them. All `/v1` routes still require an installation token.

Give the process a writable `HEYA_METADATA_DATA_DIR` for preview images and MusicBrainz downloads. Visitors' pages are cacheable for five minutes and carry an ETag. The origin compresses responses with Brotli or gzip.

For a native development build, run `docker build -t heya-metadata:local .` and `scripts/smoke-image heya-metadata:local`. The smoke test creates a disposable database, verifies the embedded OpenAPI document, applies migrations and checks readiness and queue processing.

## Schedules

```sh
heya-metadata cron list
heya-metadata cron history
heya-metadata cron once
heya-metadata cron run cleanup
heya-metadata cron set refresh '*/30 * * * *'
heya-metadata cron pause refresh
heya-metadata cron resume refresh
```

Schedules use five UTC cron fields. `set` enables the schedule from its next slot. `pause` leaves queued jobs intact. `run` queues a manual run even if paused and preserves the next slot. `once` checks all due slots then exits. A standalone scheduler never performs provider work. At least one River worker must be running to execute tasks.

| Task | Default UTC schedule | Initial state | Work |
| --- | --- | --- | --- |
| `cleanup` | `17 * * * *` | Enabled, first run due immediately | Bounded retention and lease recovery, plus removal of up to 5,000 task history rows older than 30 days |
| `refresh` | `*/15 * * * *` | Paused | Admit at most five stale observations from the worker allowlist |
| `anidb_titles` | `10 * * * *` | Paused | Check the title dump budget. The database permits one download attempt per 24 hours |
| `musicbrainz_sync` | `25 * * * *` | Paused | Import at most 24 hourly sequences |
| `musicbrainz_snapshot` | `40 2 * * 0` | Paused | Reconcile an existing subscription on Sunday. Can download many GB |
| `clickhouse_flush` | `*/5 * * * *` | Paused | Drain at most ten batches of up to 100 observations each |

To enable stale refresh, configure `HEYA_METADATA_REFRESH_PROVIDERS=tmdb,musicbrainz` on workers with those providers available, then run `cron resume refresh`. The selection covers published records with an exact external claim and a successful expired observation. Recent or upcoming releases qualify as soon as the 24-hour cache expires. Artists, TV and anime qualify after seven days. Other covered titles qualify after 30 days. Provider pauses, quotas and admission limits still apply. Failed requests, child episodes, previews, searches and inferred links are excluded. The affected count measures admissions. Check provider outcomes separately.

Bootstrap a [MusicBrainz mirror](musicbrainz.md) manually before enabling its jobs. Supply the keyring and feed access token to the worker. Use `HEYA_METADATA_FEED_DIR` and `HEYA_METADATA_SNAPSHOT_DIR` for pre-downloaded directories. Choose one scheduling mechanism for the feed. Stop the standalone `sync --follow` process before scheduling `musicbrainz_sync`.

Every ten seconds the producer locks due schedule rows, inserts jobs and advances the next slot in one PostgreSQL transaction. Replicas skip locked rows. Missed slots coalesce into one run. An outstanding run suppresses another dispatch of that task. River gives maintenance its own worker slot per worker process and a single attempt per slot. The next scheduled slot or an explicit manual run can try again. Operational worker checks for deferred lookups and expired leases continue independently, even without cron.

The status page and `/stats` show the next slot, last dispatch, latest outcome and affected count where applicable. `cron history` shows the latest 50 runs. A next slot describes configuration. An overdue slot can indicate the producer is down. Check River workers if runs remain available.

## ClickHouse catalog

Start with empty, dedicated PostgreSQL and ClickHouse databases.
For a private ClickHouse certificate authority, set `HEYA_METADATA_CLICKHOUSE_CA_PEM` to its PEM certificate.
Use ClickHouse 26.8 with [full-text indexes](https://clickhouse.com/docs/engines/table-engines/mergetree-family/textindexes).
The service rejects a change of catalog storage on a populated PostgreSQL database.

ClickHouse stores normalized observations, eligible provider responses, translations, catalog records, relationships, and searchable names.
PostgreSQL stores identities, claims, dependency identifiers, revision counters, queues, schedules, short-lived private requests, and feed cursors.
Some relationship queries use a request-scoped PostgreSQL view over selected ClickHouse results.
The view stores no documents. ClickHouse must remain available for catalog reads.

Every publication writes and verifies an immutable document in ClickHouse.
A committed delivery receipt publishes its token through `heya_visible`.
The worker retries pending receipts after a restart. Readers use the `heya_catalog` view.
Back up both databases together.

Set `HEYA_METADATA_CLICKHOUSE_URL` to the HTTP origin, for example `http://127.0.0.1:8123`. Remote origins require HTTPS. Set `HEYA_METADATA_CLICKHOUSE_DATABASE` to an existing dedicated database and provide `HEYA_METADATA_CLICKHOUSE_USER` and `HEYA_METADATA_CLICKHOUSE_PASSWORD` through secret configuration. Use the same endpoints and database on every participating process. The CLI disables redirects and proxy discovery.

```sh
export HEYA_METADATA_CATALOG_STORAGE=clickhouse
export HEYA_METADATA_MUSICBRAINZ_STORAGE=clickhouse
export HEYA_METADATA_MUSICBRAINZ_READ=true
heya-metadata migrate
heya-metadata archive enable
heya-metadata archive verify
heya-metadata archive status
heya-metadata archive analytics
```

For a local MusicBrainz mirror, [choose storage before the first snapshot](musicbrainz.md#storage). An existing subscription keeps its backend.

Apply these settings to every role.
Use `archive evidence ENTITY_UUID` to inspect verified source facts.
Use `archive get PROVIDER ENTITY_UUID` to read an eligible raw response.
Use `--normalized` to read the normalized observation.
The [MusicBrainz guide](musicbrainz.md) covers the initial import and hourly updates.

## Hybrid storage

These commands apply only to the earlier PostgreSQL catalog with a ClickHouse archive.
Keep `HEYA_METADATA_CATALOG_STORAGE=postgres` for that layout.
The ClickHouse catalog rejects legacy backfill and restore commands.

### Observation delivery and recovery

`archive enable` initializes the ClickHouse tables and views, verifies previously offloaded observations, enables upstream capture and schedules delivery. Use `archive init` for schema creation alone. Run a scheduler and worker, or run `archive flush` manually. Each pass delivers at most ten raw batches and ten normalized batches. A batch holds up to 100 documents and targets 16 MiB. `archive backfill` runs additional normalized batches for existing saved sources. It never requests providers.

For a new observation the worker commits the published result and its full facts in PostgreSQL first. Delivery writes the observation to `heya_evidence`, reads it back and verifies the SHA-256 checksum. A conditional update then replaces the PostgreSQL facts with the verified pointer and a compact summary only if the generation, revision, owner and bytes still match. An interrupted or superseded delivery cannot publish stale evidence. An unchanged refresh preserves its existing pointer. A rebuild checks every referenced document and fails closed if any are missing or corrupt. The previous published revision stays readable.

`archive evidence ENTITY_UUID` reads current normalized facts regardless of location. `archive get PROVIDER ENTITY_UUID` reads the most recent eligible upstream response. The optional `archive sample` command copies up to 1000 still-local normalized observations into a separate sample representation. Use `archive get PROVIDER ENTITY_UUID --normalized` for that sample only. The ClickHouse views `heya_relationships` and `heya_provider_metrics` include historical observations. Use the committed observation IDs in PostgreSQL for current membership.

### Restore normalized observations to PostgreSQL

This procedure preserves ClickHouse history, raw archives, and MusicBrainz subscriptions.
Keep ClickHouse available until the restore finishes.

1. Stop the workers.
2. Run `heya-metadata archive flush` until `heya-metadata archive status` reports zero pending documents.
3. Run `heya-metadata archive verify`.
4. Run `heya-metadata archive restore`.
5. Check that `heya-metadata archive status` reports `hybrid: false` and zero archived observations.

Restore disables offloading and pauses scheduled delivery before reading the first batch.
If a batch fails, correct the archive or connection problem.
Run `heya-metadata archive restore` again to restore the remaining observations.

### Capture boundaries

The ClickHouse catalog sends eligible responses directly to ClickHouse. Legacy hybrid mode buffers eligible responses in PostgreSQL. `HEYA_METADATA_ARCHIVE_RAW=1` also allows raw-only capture without normalized offload. In legacy mode, PostgreSQL holds pending upstream responses until ClickHouse acknowledges them. Delivery retries use the same sequence and replacement key. New captures stop at 10,000 buffered rows or 256 MiB. The receipt and published projection are independent of raw delivery. Earlier upstream bodies cannot be reconstructed from normalized evidence.

Only identity-checked catalogue responses qualify. Authentication, searches, video and preview endpoints, fingerprint responses, lyrics and known sensitive fields are excluded. Responses with detected signed URLs or preview fields may be skipped. This filter cannot guarantee arbitrary upstream payloads are free of sensitive data. Use trusted providers and a private database. Set provider-specific retention and licensing policies before production. History has no automatic expiry yet.

### Backup and restore

Stop writers and workers. Save matching PostgreSQL and ClickHouse backups. Exclude temporary fingerprints and signed preview links from logical dumps with `pg_dump --exclude-table-data=public.fingerprint_input --exclude-table-data=public.deezer_preview`. Treat the backups as private.

After restoring both stores, run `heya-metadata migrate`, `heya-metadata archive verify` for hybrid storage and `heya-metadata catalog reset-stream` before reopening traffic. Clients must [reconcile both feeds](api.md#two-feeds-two-cursors) and refresh without old ETags. Lost fingerprint input needs explicit resubmission.

## Image cache

The catalogue serves same-origin WebP previews under `/images/v1/{digest}.webp`. It chooses [provider sizes](../src/http/browse/images.rs) where available and downscales larger AniList posters. Identical concurrent requests share one conversion.

- Browsers cache each ETag for seven days with `private, max-age=604800, immutable`. A conditional request can return 304.
- The [disk cache](../src/http/browse/cache/disk.rs) caps WebP payloads at 5 GB, evicts the least recently used files and expires previews after 30 days. Each server locks its own directory.
- Previews live in `previews-v1` under `HEYA_METADATA_DATA_DIR`, `.data` in the working directory by default. The standalone Make targets use this checkout's `.data` and the V3 targets use `.data/metadata` in the combined checkout. With a provider fixture, previews are off unless `HEYA_METADATA_DATA_DIR` is set.
- Up to five conversions run at once. Downloads time out after eight seconds and are limited to 8 MiB. Failures suppress retries for five minutes. Check `image_cache` in `/stats` for size, hits, misses and failures.

## Operator commands

Run the binary with `HEYA_METADATA_DATABASE_URL` set to the intended database. Set `ID` to a published UUID for the examples below. For local Compose, use `make meta ARGS='catalog failures'` to inspect failures in the development database.

```sh
heya-metadata catalog discover '{"kind":"tv","ids":{"tmdb":"1396"}}'
heya-metadata catalog search 'Breaking Bad' --kind tv
heya-metadata catalog get "$ID"
heya-metadata catalog links "$ID" --relation cast --limit 10
heya-metadata catalog rebuild "$ID"
heya-metadata catalog changes --limit 25
heya-metadata catalog failures
```

- **Recovery** — Use `provider pause --source omdb` or `provider resume --source omdb`. Restart workers after correcting credentials. Retry an existing record with `catalog retry ID --section ratings`, an initial lookup with `catalog retry-source '<discovery JSON>'`, or permit a failed search to be sent again with `catalog allow-resubmit GENERATION`. A parked provider response requires operator action. Local quota exhaustion before a call is the exception.
- **Corrections** — `catalog correct reject|merge OLD --target SURVIVOR --actor NAME --reason TEXT` records a decision. A merge moves compatible claims, rebuilds affected parents and redirects the old ID. `catalog correct retire ID --actor NAME --reason TEXT` publishes a deletion. Busy records, incompatible claims and corrections exceeding 500 affected parents are refused.
- **Unpublished references** — A TMDB episode or MusicBrainz artist, release or recording can confirm two previously separate references in a single provider response. Only untouched single-claim placeholders without saved data or operator decisions can be absorbed. This emits a redirect and rebuilds up to 20 referring parents in the same transaction. Conflicting saved identities still require operator review.
- **Episode orders** — `catalog import ID orders FILE` takes a [reviewed order extract](../tests/fixtures/oneals.json). Anime also accepts `anime_lists` [rows](../tests/fixtures/cours.json) or `anidb` XML. Review the ID and scope first. These are privileged local operations. Up to 64 AniDB entries can coexist on one series. Page `relation=franchise` for their types and titles, and `relation=related_anime` for explicit edges. MAL, AniList and Kitsu remain cour-specific references.

### Seeds and coverage

Start the worker before running `heya-metadata catalog enrich`. It checks every published record for missing provider sections and reports how many records it checked and how many requests it queued. Pass a Heya UUID to check just one record. You can run this command again after adding provider credentials. It skips unvisited MusicBrainz entries, references without a saved record, and previously attempted sources. Use `catalog retry` for a failed section after fixing the cause.

`make seed` uses [showcase.json](../seeds/showcase.json). For a smaller live import, use `make meta ARGS='catalog seed path/to/file.json'` with a configured worker. The seed command feeds the queue in batches and waits up to 15 minutes. Reruns reuse saved identities and fresh sections. Check `catalog failures` for parked items.

```json
[
  {"kind":"movie","scheme":"tmdb","ids":["603","604"],"sections":["ratings"]},
  {"kind":"tv","scheme":"tmdb","ids":["1396"]},
  {"kind":"season","scheme":"tmdb_order","ids":["1396/1"]}
]
```

To inspect gaps, set `ID` to a published record. The following commands only read saved data.

```sh
make meta ARGS='catalog coverage --domain tv --limit 10'
make meta ARGS="catalog coverage --id $ID"
make meta ARGS="catalog coverage-plan --id $ID --provider tmdb --limit 10" > plan.json
```

Review `plan.json` before running `make meta ARGS='catalog seed plan.json'`. It submits the remaining entries to live providers. Coverage can show gaps without a safe lookup. The planner requires native episode addresses or verified music links. Use `catalog coverage-plan --help` for supported filters.

### Review editions

On an artist page expand **Review editions**, search by release or provider, select the editions, enter a reason and choose **Group selected**, **Separate** or **Use automatic matching**. The local browser records the actor as `local-catalog`. Use the CLI for an individually named reviewer. Only the operator can use this control, and it requires a same-origin request. Anyone with a shell on the server can review the catalogue.

Operators can inspect the UUIDs and correct one artist's grouping with the metadata CLI. Set `ARTIST` to the artist UUID and `A` and `B` to the release or release-group UUIDs returned in `versions`.

```sh
heya-metadata catalog discography "$ARTIST"
heya-metadata catalog grouping separate "$ARTIST" "$A" --actor "$USER" --reason 'Separate recording'
heya-metadata catalog grouping join "$ARTIST" "$A" "$B" --actor "$USER" --reason 'Confirmed editions'
heya-metadata catalog grouping reset "$ARTIST" "$A" "$B" --actor "$USER" --reason 'Restore automatic grouping'
```

Each command validates the entire selection. A join pins exactly the specified versions together. A separation pins each selected version on its own. Reset restores automatic matching for the specified IDs. The most recent decision per artist and member applies. Audit history stays in PostgreSQL. Identity claims, provider data and the change stream are untouched. Refresh the discography to see a review, even if the artist record's revision did not change.

## Anime mappings

Set `ANIME_ID` to the Heya UUID of an anime with a TVDB series ID. `catalog anime-lists` makes **one** explicit download of the [Fribb mapping file](https://github.com/Fribb/anime-lists) for up to 64 selected series. The CLI caps the download at 12 MiB. It refreshes a shared index of unambiguous AniList and MyAnimeList IDs mapped to TMDB shows and films, then rebuilds the selected series with matching facts. For a series without an imported mapping, the worker can load the same file on demand. It shares a successful download across series for 24 hours in memory. The worker saves only the rows for the requested TVDB ID and uses unique cour mappings to request provider details. To refresh offline, pass `--file /path/to/anime-list-mini.json` with the complete file. For a single series extract, use `catalog import "$ANIME_ID" anime_lists extract.json` to leave the shared index untouched.

```sh
heya-metadata catalog anime-lists "$ANIME_ID"
heya-metadata catalog links "$ANIME_ID" --relation cour
```

With a matching ID in that output, request individual sections using `catalog ensure` or `POST /v1/catalog/{id}/ensure?section=...`. For 86 EIGHTY-SIX, examples include `anidb:15441`, `anidb:16172`, `kitsu:43066`, `anilist:116589` and `mal:41457`. Unmapped or ambiguous identifiers are rejected before admission. Inspect `franchise`, `entry_title`, `episode` and `placement` relationships. Different entries can have distinct titles, dates, roles and numbering.

Run `make meta ARGS='catalog sync-anime-titles'` once or enable `heya-metadata cron resume anidb_titles` for daily refreshes. The shared database reserves an attempt for 24 hours before the request. A failed transfer leaves the prior index intact. A trusted local XML or XML.gz file can be imported with `--file PATH`. Use `catalog anime-titles 呪術廻戦` or `GET /v1/anime/titles?q=呪術廻戦` to look up aliases. Only verified Anime Lists mappings add a Heya series UUID. Browsing and searching never download the dump.

## Verification

Run the checks from the repository root. Run `make build` before invoking a Python test directly. The database suites use disposable containers and synthetic providers. Set `HEYA_TEST_BACKEND` to an absolute path to the Heya media server binary to add cross-service integration tests.

| Command | What it exercises |
| --- | --- |
| `python3 tests/dev.py` | Isolated reloads, build failures, shutdown, ignored assets and build environment isolation for the server and worker |
| `make check` | Formatting, strict Clippy, Rust tests, API examples and client protocol checks |
| `make acceptance` | Metadata HTTP and CLI, worker shutdown, private API, clean migration, sample seed, four domains, synchronization and synthetic backup restore |
| `make workload` | Separate high-volume, timeout, failure, saturation, crash and recovery cases |
| `make scale` | Seven query plans and concurrent reads on 200,000 synthetic projections in disposable PostgreSQL |
| `make columnar` | ClickHouse delivery, offline reads, mirror checkpoints and pruning with disposable databases |
| `python3 tests/idle.py` | Repeatable 30-minute after-load measurement on a disposable database. Use `--seconds 180 --interval 60` for a short run. |

The Rust [edition test](../src/catalog/discography/tests.rs) uses [public release metadata](../tests/validation/editions.json.gz) extracted from the legacy cache by [deterministic sampling](../tests/validation/sample.py). It hides album IDs and compares joined edition pairs with their original MusicBrainz groups. Run `cargo test --locked -p heya-metadata legacy_edition_validation -- --nocapture` to inspect the result.
