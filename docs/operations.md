# Run the service

This guide covers the operation of your own Heya Metadata service: roles, settings, schedules, backups and commands.
The [README](../README.md#get-it-running) starts one on your computer. [Providers](providers.md) covers the keys, and [MusicBrainz](musicbrainz.md) covers the mirror.

[Service roles](#service-roles) · [Database](#database) · [Settings](#settings) · [Container](#container) · [Schedules](#schedules) · [Backup and restore](#backup-and-restore) · [Image cache](#image-cache) · [Operator commands](#operator-commands) · [Anime mappings](#anime-mappings) · [Cloudflare](#hold-answers-at-cloudflare)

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

Run the binary or the [container](#container) for a deployment. The Make targets always use the development database.
The default listener is `127.0.0.1:3071`. Set `HEYA_METADATA_LISTEN` to change it, and `HEYA_METADATA_PUBLIC_URL` to set the base of shared links.

The service speaks HTTP only. Put a proxy with TLS in front of it, and keep health, stats and docs on a trusted network.
Only the operator can review editions and read the evidence tabs. The operator sends requests from the server itself to a loopback address, without proxy forwarding headers.

Use `/health/live` for HTTP, `/health/ready` for database and migration checks, and `/stats` for provider and queue activity. Use `--log-json` for structured logs and `RUST_LOG` for filtering.

## Database

The service keeps everything in one PostgreSQL 18 database. All tables are in the schema `heya`. See the [schema notes](../migrations/README.md).

- Connect directly or through session pooling. Each connection creates temporary tables for the change feed.
- Run `heya-metadata migrate` with a role that can create schemas, tables and the `pg_trgm` extension.
- Reserve tens of gigabytes for a full MusicBrainz mirror and its indexes.

## Settings

| Variable | Default | Use |
| --- | --- | --- |
| `HEYA_METADATA_DATABASE_URL` | None, required | The PostgreSQL database of every role |
| `HEYA_METADATA_LISTEN` | `127.0.0.1:3071` | HTTP listener |
| `HEYA_METADATA_MUSICBRAINZ_LISTEN` | Off | Separate listener for the [MusicBrainz API](musicbrainz.md#answer-the-musicbrainz-api). Trusted network only |
| `HEYA_METADATA_MUSICBRAINZ_PUBLIC` | `false` | Answer the [MusicBrainz API](musicbrainz.md#answer-the-musicbrainz-api) at the ordinary address too, for everybody, with an allowance for each visitor |
| `HEYA_METADATA_CLOUDFLARE_ZONE` | None | Zone ID of the public address at Cloudflare, to [flush changed answers](#hold-answers-at-cloudflare) |
| `HEYA_METADATA_CLOUDFLARE_PURGE_TOKEN` | None | Secret. API token that may purge the cache of that zone and nothing else |
| `HEYA_METADATA_PUBLIC_URL` | None | Base address of the public site |
| `HEYA_METADATA_CRON` | `false` | Run the scheduler in `serve` or `worker` |
| `HEYA_METADATA_WORKER` | `false` | Run a worker in `serve` |
| `HEYA_METADATA_LOG_JSON` | `false` | Write JSON logs, as with `--log-json` |
| `HEYA_METADATA_DATA_DIR` | `.data` | Image previews, MusicBrainz downloads and the last list of releases |
| `HEYA_METADATA_RELEASES` | GitHub | Where the download page reads the releases of Heya. `off` asks nobody |

[Provider settings](providers.md#worker-configuration) lists credentials and provider switches. [MusicBrainz](musicbrainz.md) lists import settings. Set `RUST_LOG` to filter logs.

## Container

The image runs as UID and GID 10001, listens on port 3071 and defaults to `serve`. It includes CA certificates and `gpgv`. Mount a verified MusicBrainz keyring separately for mirror imports. Give the import process writable storage sized for its archives.

Put `HEYA_METADATA_DATABASE_URL` in a private environment file outside the repository. Set `HEYA_ENV_FILE` to its path. Make sure the container can reach the database. This example publishes HTTP on the host's loopback interface.

```sh
image=ghcr.io/heyamedia/heya-metadata:latest
docker pull "$image"
docker run --rm --env-file "$HEYA_ENV_FILE" "$image" migrate
docker run --rm --env-file "$HEYA_ENV_FILE" -p 127.0.0.1:3071:3071 "$image" serve
```

Pass `worker` or `cron` in place of `serve` for separate processes, or use `serve --worker --cron` to run them together. Configure [provider credentials](providers.md) on workers.

### Public website

`serve` also serves the catalog website, with the same pages and controls on every listener. Put a public site behind a proxy that adds forwarding headers, such as Cloudflare.

- **Visitors** can play, preview and load details. Each visitor has an allowance for each minute, and crawlers cannot start these actions. The actions accept the origin of the requested host and that of `HEYA_METADATA_PUBLIC_URL`.
- **Documents:** One address may have 3,000 new documents made a minute. Set `HEYA_METADATA_STRANGER_DOCUMENTS` to change that.
- **Forwarding headers** count only from a proxy on a private network. The proxy must add the address that it sees to `x-forwarded-for`. `cf-connecting-ip` counts only when that address belongs to Cloudflare. `HEYA_METADATA_CLOUDFLARE_RANGES` replaces the published ranges.
- **API:** [Lookups](api.md#access) need no token. The service remembers the address in memory for up to six minutes for limits and provider turns. A separate worker asks HTTP which provider job comes next. Only the provider and job number pass between them. If HTTP is unavailable the worker follows arrival order.

Give the process a writable `HEYA_METADATA_DATA_DIR` for preview images and MusicBrainz downloads. Visitors' pages are cacheable for five minutes and carry an ETag. The origin compresses responses with Brotli or gzip.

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

Schedules use five UTC cron fields.

`set` enables the schedule from its next slot. `pause` leaves queued jobs intact. `run` queues a manual run even if paused and preserves the next slot. `once` checks all due slots, then exits.

A standalone scheduler never does provider work. At least one worker must run to execute the tasks.

| Task | Default UTC schedule | Initial state | Work |
| --- | --- | --- | --- |
| `cleanup` | `17 * * * *` | Enabled, first run due immediately | Recover expired leases and remove [old data](#retention) |
| `refresh` | `*/15 * * * *` | Paused | Ask again for [old answers](#schedules) of the listed providers |
| `anidb_titles` | `10 17 * * *` | Paused | Download the AniDB title list, at most once in 24 hours |
| `thexem_maps` | `20 5 * * *` | Enabled, first run due immediately | Read which shows TheXEM has a map for, and ask for new maps and those older than a week |
| `viewing_orders` | `40 * * * *` | Enabled | Bring the viewing orders up to date. The packs are downloaded at most once a day |
| `anime_collections` | `50 * * * *` | Enabled | Read new [AniList relations](api.md#viewing-orders) and bring the anime collections up to date |
| `musicbrainz_sync` | `25 * * * *` | Paused | Import the hourly packets that the feed has |
| `musicbrainz_snapshot` | `40 2 * * 0` | Paused | Reconcile the loaded mirror with a full export on Sunday. Can download many GB |
| `artist_join` | `*/2 * * * *` | Enabled | Join store artists to their MusicBrainz records. Does nothing until you [set it up](#join-store-artists) |

To enable stale refresh, configure `HEYA_METADATA_REFRESH_PROVIDERS=tmdb,musicbrainz` on workers with those providers available, then run `cron resume refresh`.
Provider pauses, quotas and admission limits still apply. The affected count measures admissions, so check the results of the providers separately.

The selection covers saved records that hold the provider's ID and whose last answer is old. Failed first requests, songs, previews and searches are excluded.

| Record | Qualifies after |
| --- | --- |
| Show in production, with its running and announced seasons at TMDB | 7 days |
| Title or album of the last year | 7 days |
| Where a title can be watched | 7 days |
| Any other covered record, and the ratings of episodes at OMDb | 30 to 44 days, so that they do not all come due on one day |

Nothing is read more than once a week. Shows in production have a share of their own. A provider with an [allowance](providers.md) is left alone once half of it is used. A changed season names its show in the change feed.

Bootstrap a [MusicBrainz mirror](musicbrainz.md) manually before enabling its jobs. Supply the keyring and feed access token to the worker. Use `HEYA_METADATA_FEED_DIR` and `HEYA_METADATA_SNAPSHOT_DIR` for pre-downloaded directories. Choose one scheduling mechanism for the feed. Stop the standalone `sync --follow` process before scheduling `musicbrainz_sync`.

Every ten seconds the scheduler locks due tasks, inserts jobs and advances the next slot in one transaction. Replicas skip locked rows. Missed slots become one run. An outstanding run suppresses another dispatch of that task.

River gives maintenance its own worker slot per worker process and a single attempt per slot. The next scheduled slot or an explicit manual run can try again. Operational worker checks for deferred lookups and expired leases continue independently, even without cron.

The status page and `/stats` show the next slot, last dispatch, latest outcome and affected count where applicable. `cron history` shows the latest 50 runs. A next slot describes configuration. An overdue slot can indicate the producer is down. Check River workers if runs remain available.

### Join store artists

The `artist_join` task joins at most 20 artists in each run. It has two sources, and both are off without their file:

- `~/.cache/heya/import/artist-merge-before/pairs.tsv` lists pairs of UUIDs, one pair on each line.
- An empty file `~/.cache/heya/import/shop-artists/on` lets the task join new store artists as `join-shop-artists` does.

The service cannot undo a join. It writes the former rows and a `restore.sql` beside the list first.

### Retention

| Data | Removed after |
| --- | --- |
| Finished private lookups | 30 days |
| Change feed entries | 90 days |
| Searches that nobody repeated | 30 days |
| Task history, up to 5,000 rows for each run | 30 days |

The `cleanup` task and the worker apply these limits.

## Backup and restore

This procedure copies the database and restores it. The database holds the catalog, the MusicBrainz mirror, queues, schedules and lookup receipts.

### Prerequisites

- PostgreSQL 18 client tools
- `DATABASE` set to the database URL
- An empty target database, with `TARGET` set to its URL

### Procedure

1. Run `pg_dump --format=custom --file=heya-metadata.dump "$DATABASE"`.
2. Treat the dump as private. It holds provider answers and receipts.
3. Stop the API, workers and scheduler before a restore.
4. Run `pg_restore --no-owner --exit-on-error --dbname="$TARGET" heya-metadata.dump`.
5. Set `HEYA_METADATA_DATABASE_URL` to the target database.
6. Run `heya-metadata migrate`.
7. Run `heya-metadata catalog reset-stream`.
8. Start the service.

Clients must [reconcile the change feed](api.md#results-and-catalog-changes) and refresh without old ETags.

### Verification

Run `heya-metadata stats` and check the record counts. Run `heya-metadata musicbrainz status` and check the checkpoint.

### Recovery

If the restore fails, keep the source database. Drop the incomplete target, create an empty one and repeat the restore.

## Image cache

The catalog serves same-origin WebP previews under `/images/v1/{digest}.webp`. It chooses [provider sizes](../src/http/browse/images.rs) where available and downscales larger AniList posters. Identical concurrent requests share one conversion.

- Browsers cache each ETag for seven days with `private, max-age=604800, immutable`. A conditional request can return 304.
- The [disk cache](../src/http/browse/cache/disk.rs) caps WebP payloads at 5 GB, evicts the least recently used files and expires previews after 30 days. Each server locks its own directory.
- Previews live in `previews-v1` under `HEYA_METADATA_DATA_DIR`, `.data` in the working directory by default. The Make targets use `.data` in the checkout. With a provider fixture, previews are off unless `HEYA_METADATA_DATA_DIR` is set.
- Up to five conversions run at once. Downloads time out after eight seconds and are limited to 8 MiB. Failures suppress retries for five minutes. Check `image_cache` in `/stats` for size, hits, misses and failures.

## Operator commands

Run the binary with `HEYA_METADATA_DATABASE_URL` set to the intended database. Set `ID` to a published UUID for the examples below. For local Compose, use `make meta ARGS='catalog failures'` to inspect failures in the development database.

```sh
heya-metadata catalog discover '{"kind":"tv","ids":{"tmdb":"1396"}}'
heya-metadata catalog search 'Breaking Bad' --kind tv
heya-metadata catalog get "$ID"
heya-metadata catalog links "$ID" --relation cast --limit 10
heya-metadata catalog changes --limit 25
heya-metadata catalog failures
```

- **Recovery** — Use `provider pause --source omdb` or `provider resume --source omdb`. Restart workers after correcting credentials. Retry an existing record with `catalog retry ID --section ratings`, an initial lookup with `catalog retry-source '<discovery JSON>'`, or permit a failed search to be sent again with `catalog allow-resubmit SOURCE`. `catalog failures` shows the `source` number.
- **Corrections** — `catalog correct merge ID --target SURVIVOR` moves everything of one record to another of the same kind. `catalog correct retire ID` removes a record. Clients learn of both from the change feed. Neither can be undone, so [back up](#backup-and-restore) first.
- **Parsing again** — `reparse` reads the kept provider answers and saves them again. It contacts no provider. Limit it with `--provider NAME` and `--limit N`.
- **Episode orders** — `catalog import ID orders FILE` takes a [reviewed order extract](../tests/fixtures/oneals.json). Anime also accepts `anime_lists` [rows](../tests/fixtures/cours.json) or `anidb` XML. Review the ID and scope first.

Up to 64 AniDB entries can coexist on one series. Page `relation=franchise` for their types and titles, and `relation=related_anime` for explicit edges. MAL, AniList and Kitsu remain cour-specific references.

### Other commands

| Command | Use |
| --- | --- |
| `migrate` | Apply the database and queue migrations |
| `stats [--json]` | Show service and queue counts |
| `queue-ping` | Queue a job to check a worker |
| `provider pause` or `resume`, with `--source NAME` | Stop or allow new provider requests |
| `budget NAME LIMIT` | Set the AniDB, OMDb, Last.fm or YouTube allowance |
| `sql FILE` | Run a file of SQL steps. Each step starts with `-- step: name` and commits by itself |
| `openapi` | Print the API contract without a database |

The repair commands `release-types`, `announce-release-types`, `queue-artist-lists`, `shop-pages`, `move-albums`, `part-releases`, `join-shop-artists`, `shop-dates`, `picture-votes` and `explicit-marks` correct older records or queue missing lists. `heya-metadata <command> --help` describes each one.

### Find missing numbers again

`heya-metadata mend <part>` applies the present rules to records that were saved before them. It reads kept answers only and asks no provider. The parts are:

- `episodes`: TVDB IDs of episodes that a run of days proves.
- `seasons`: AniDB IDs of anime seasons, of their episodes, and of series that AniDB counts as one entry.
- `marks`: which shows named only in TMDB's lists are anime.
- `names`: tells media servers of artists whose only Latin name is the one to sort by.

Without `--apply`, the command changes nothing. It prints the counts before and after, and examples; `--examples 50` shows more of them. To write the change, name a new file: `heya-metadata mend seasons --apply seasons.before`. The file keeps every row as it was. `heya-metadata mend --back seasons.before` puts those rows back and leaves rows that changed in the meantime.

### Seeds and coverage

Start the worker before running `heya-metadata catalog enrich`. It checks every published record for missing provider sections and reports how many records it checked and how many requests it queued. Pass a Heya UUID to check one record. You can run this command again after adding provider credentials. It skips unvisited MusicBrainz entries, references without a saved record, and previously attempted sources. Use `catalog retry` for a failed section after fixing the cause.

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

1. Expand **Review editions** on the page of an artist.
2. Search by release or provider, and select the editions.
3. Enter a reason.
4. Choose **Group selected**, **Separate** or **Use automatic matching**.

The local browser records the actor as `local-catalog`. Use the CLI for an individually named reviewer. Only the operator can use this control, and it requires a same-origin request. Anyone with a shell on the server can review the catalog.

Operators can inspect the UUIDs and correct one artist's grouping with the metadata CLI. Set `ARTIST` to the artist UUID and `A` and `B` to the release or release-group UUIDs returned in `versions`.

```sh
heya-metadata catalog discography "$ARTIST"
heya-metadata catalog grouping separate "$ARTIST" "$A" --actor "$USER" --reason 'Separate recording'
heya-metadata catalog grouping join "$ARTIST" "$A" "$B" --actor "$USER" --reason 'Confirmed editions'
heya-metadata catalog grouping reset "$ARTIST" "$A" "$B" --actor "$USER" --reason 'Restore automatic grouping'
```

Each command validates the entire selection. A join pins exactly the specified versions together. A separation pins each selected version on its own. Reset restores automatic matching for the specified IDs.

The most recent decision per artist and member applies. The decisions stay in PostgreSQL. IDs, provider data and the change stream are untouched. Refresh the discography to see a review, even if the artist record's revision did not change.

## Anime mappings

Set `ANIME_ID` to the Heya UUID of an anime with a TVDB series ID. `catalog anime-lists` makes **one** explicit download of the [Fribb mapping file](https://github.com/Fribb/anime-lists) for up to 64 selected series. The download may have at most 12 MiB. It refreshes a shared index of unambiguous AniList and MyAnimeList IDs mapped to TMDB shows and films, then rebuilds the selected series with matching facts.

For a series without an imported mapping, the worker can load the same file on demand. It shares a successful download across series for 24 hours in memory. The worker saves only the rows for the requested TVDB ID and uses unique cour mappings to request provider details.

To refresh offline, pass `--file /path/to/anime-list-mini.json` with the complete file. For a single series extract, use `catalog import "$ANIME_ID" anime_lists extract.json` to leave the shared index untouched.

```sh
heya-metadata catalog anime-lists "$ANIME_ID"
heya-metadata catalog links "$ANIME_ID" --relation cour
```

With a matching ID in that output, request individual sections using `catalog ensure` or `POST /v1/catalog/{id}/ensure?section=...`. For 86 EIGHTY-SIX, examples include `anidb:15441`, `anidb:16172`, `kitsu:43066`, `anilist:116589` and `mal:41457`. Unmapped or ambiguous identifiers are rejected before admission. Inspect `franchise`, `entry_title`, `episode` and `placement` relationships. Different entries can have distinct titles, dates, roles and numbering.

Run `make meta ARGS='catalog sync-anime-titles'` once or enable `heya-metadata cron resume anidb_titles` for daily refreshes. The database reserves an attempt for 24 hours before the request. A failed transfer leaves the prior index intact. A trusted local XML or XML.gz file can be imported with `--file PATH`.

Use `catalog anime-titles 呪術廻戦` or `GET /v1/anime/titles?q=呪術廻戦` to look up aliases. A title adds a series UUID only when that series has a TMDB or TVDB ID. Browsing and searching never download the dump.

## Verification

1. Open `/health/ready`. It answers with success when the database and its migrations are ready.
2. Run `heya-metadata queue-ping`, then look at `/stats`. A running worker completes the test job.
3. Open `/status` for the state of the providers.

[Develop the service](develop.md#test) lists the tests of the code.

## Hold answers at Cloudflare

Without a flush, Cloudflare holds a finished answer for up to an hour. Set both `HEYA_METADATA_CLOUDFLARE_` settings to hold answers until a record in them changes:

- Lookups and browses of the MusicBrainz API, and records, links and discographies of the `/v1` API: a year.
- Pages of one record: a week. A visit also brings a record up to date, so its page has to be asked for now and then.
- Searches, ISRC lookups, lists and errors keep their short times.

The worker flushes changed answers within seconds, and once more two minutes later. It names addresses, up to 100 in a request. Pages are named by tag, with at most two requests a minute, because all free zones of an account share a small allowance for tags. A new version of the service flushes the whole zone once, so use this only for a zone that serves nothing else.

When the flush has not worked for ten minutes, new answers go back to the short times. The log then says `could not flush the edge` and why. After a success it says `Flushed the edge` and how many answers are `left`.

The cache rule must respect the origin’s `Cache-Control`, including `private, no-store` on lookup results.

The tables `edge_answers`, `edge_changes` and `edge_state` hold only public addresses and record IDs.

### Limit the speed of one address

`heya.media` has one rate limiting rule at Cloudflare: 300 requests in 10 seconds for each address, for the whole host. Above it, the address gets `429` for 10 seconds. Answers from the cache do not count. The free plan allows one such rule, and only a period of 10 seconds.

The service has its own limit of 12,000 requests a minute for whoever reaches it another way.
